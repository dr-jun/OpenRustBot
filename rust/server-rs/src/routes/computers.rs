//! F18 (Local Computer Control, Bot Computers, Boxes, Frames, VPS, Team Computers) and
//! F21 (Cloud Computer Recovery & Desktop Viewer) HTTP routes:
//!
//! - `GET/POST/PATCH/... /api/team-computers[/{id}[/{provision,join,sleep,control}]]`
//!   (`server/routes/computers.ts:112-209`)
//! - `GET /api/computers/boxes`, `POST /api/computers/boxes/{id}/{sleep,delete}`
//!   (`server/routes/computers.ts:212-247`)
//! - `GET /api/computers/frames` (`server/routes/computer-frames.ts`)
//! - `GET /api/computers/vps`, `POST /api/computers/vps/{id}/remove`
//!   (`server/routes/computers.ts:248-290`)
//! - `GET /api/local-computer`, `GET /api/local-computer/instances`,
//!   `POST /api/local-computer/{pull,run,start,stop,remove,screenshot}`
//!   (`server/routes/computers.ts:292-351`; `POST /api/local-computer/interrupt` stays in `bot_settings.rs`)
//! - `GET /api/bots/{id}/local-computer`,
//!   `POST /api/bots/{id}/local-computer/{run,start,stop,remove,screenshot,join}`
//!   (`server/routes/computers.ts:353-469`)
//! - `GET /api/bots/{id}/computer`, `GET/POST /api/bots/{id}/computer/control`,
//!   `POST /api/bots/{id}/computer/viewer-close`,
//!   `POST /api/bots/{id}/computer/{provision,join,sleep,exec,screenshot,remove}`
//!   (`server/index.ts:14854-15052`)
//! - `POST /api/desktop/shared-computer-control` (`server/index.ts:12658-12671`)
//! - `GET/POST /api/bots/{id}/computer/recovery` (`server/routes/cloud-computer-recovery.ts`)
//! - `ANY /api/desktop-viewer/*` (`server/routes/desktop-viewer.ts`)
//!
//! Explicit `501` (`Answer::NotPorted`) boundaries are returned ONLY before mutating state when a
//! live Boat account, VPS SSH alias, or host container runtime (`docker`/`podman`/`container`) is
//! actually configured/present and the request requires contacting it.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use crate::app_config::is_valid_ssh_alias;
use crate::computers::{
    CLOUD_COMPUTER_BUSY_ERROR, ComputerControl, ControlSnapshot,
    DEFAULT_LOCAL_VM_IDLE_TIMEOUT_MINUTES, DEFAULT_LOCAL_VM_MAX_INSTANCES, DEFAULT_LOCAL_VM_MODE,
    LocalVmTarget, MAX_REMOTE_COMMAND_LENGTH, SHARED_VM_CONTROL_KEY, SHARED_VM_VIEWER,
    TeamComputerRecord, TeamComputers, find_container_runtimes, has_recorded_boat_deletion,
    is_control_lease_id, is_desktop_viewer_target, is_managed_vps_container_name, is_zod_uuid,
    local_vm_payload_no_runtime, map_computers_unconfigured, parse_desktop_viewer_route,
    parse_team_computer_assignment, parse_team_computer_create, per_bot_local_vm_target,
    pool_local_vm_target, resolve_surface, section_key, shared_local_vm_target,
    team_computer_owner, unconfigured_vps_bot_computer_payload, viewer_target_id,
    vps_aliases_in_play, vps_container_name, vps_ssh_alias_for_bot, vps_ssh_alias_from_cfg,
};
use crate::js::{Obj, get_bool, get_str, now_ms, stringify_raw, trim, utf16_len};
use crate::store::Store;
use crate::turn::App;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{
    Answer, Incoming, NO_SUCH_BOT, is_id, json_answer, param, read_body, read_body_limited, refuse,
};

/// `readBody(req, 1024)` (`server/index.ts:12660`).
pub(super) const SHARED_COMPUTER_CONTROL_BODY_LIMIT_BYTES: usize = 1024;

const PRIVATE_NO_STORE: &str = "private, no-store";

pub(super) const ROUTES: &[RouteSpec] = &[
    // Team Computers (`server/routes/computers.ts:112-209`)
    RouteSpec {
        label: "ANY /api/team-computers",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("team-computers")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_team_computers(&req, None, None)),
    },
    RouteSpec {
        label: "ANY /api/team-computers/{id}",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("team-computers"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.handle_team_computers(&req, Some(p[0]), None)
        }),
    },
    RouteSpec {
        label: "ANY /api/team-computers/{id}/provision",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("team-computers"), Seg::Id, Seg::Lit("provision")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.handle_team_computers(&req, Some(p[0]), Some("provision"))
        }),
    },
    RouteSpec {
        label: "ANY /api/team-computers/{id}/join",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("team-computers"), Seg::Id, Seg::Lit("join")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.handle_team_computers(&req, Some(p[0]), Some("join"))
        }),
    },
    RouteSpec {
        label: "ANY /api/team-computers/{id}/sleep",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("team-computers"), Seg::Id, Seg::Lit("sleep")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.handle_team_computers(&req, Some(p[0]), Some("sleep"))
        }),
    },
    RouteSpec {
        label: "ANY /api/team-computers/{id}/control",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("team-computers"), Seg::Id, Seg::Lit("control")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.handle_team_computers(&req, Some(p[0]), Some("control"))
        }),
    },
    // Boxes & Frames & VPS (`server/routes/computers.ts:212-290`, `computer-frames.ts`)
    RouteSpec {
        label: "GET /api/computers/boxes",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("computers"), Seg::Lit("boxes")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, _| app.get_computers_boxes()),
    },
    RouteSpec {
        label: "POST /api/computers/boxes/{id}/sleep",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("computers"),
            Seg::Lit("boxes"),
            Seg::Id,
            Seg::Lit("sleep"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_computers_box_action(&req, p[0], "sleep")
        }),
    },
    RouteSpec {
        label: "POST /api/computers/boxes/{id}/delete",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("computers"),
            Seg::Lit("boxes"),
            Seg::Id,
            Seg::Lit("delete"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_computers_box_action(&req, p[0], "delete")
        }),
    },
    RouteSpec {
        label: "GET /api/computers/frames",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("computers"), Seg::Lit("frames")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, _| app.get_computers_frames()),
    },
    RouteSpec {
        label: "GET /api/computers/vps",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("computers"), Seg::Lit("vps")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, _| app.get_computers_vps()),
    },
    RouteSpec {
        label: "POST /api/computers/vps/{id}/remove",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("computers"),
            Seg::Lit("vps"),
            Seg::Id,
            Seg::Lit("remove"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.post_computers_vps_remove(&req, p[0])),
    },
    // Shared Local Computer (`server/routes/computers.ts:292-351`)
    RouteSpec {
        label: "GET /api/local-computer",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("local-computer")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.get_local_computer(&req)),
    },
    RouteSpec {
        label: "GET /api/local-computer/instances",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("local-computer"), Seg::Lit("instances")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, _| app.get_local_computer_instances()),
    },
    RouteSpec {
        label: "POST /api/local-computer/pull",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("local-computer"), Seg::Lit("pull")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.post_local_computer_action(&req, "pull")),
    },
    RouteSpec {
        label: "POST /api/local-computer/run",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("local-computer"), Seg::Lit("run")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.post_local_computer_action(&req, "run")),
    },
    RouteSpec {
        label: "POST /api/local-computer/start",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("local-computer"), Seg::Lit("start")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.post_local_computer_action(&req, "start")),
    },
    RouteSpec {
        label: "POST /api/local-computer/stop",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("local-computer"), Seg::Lit("stop")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.post_local_computer_action(&req, "stop")),
    },
    RouteSpec {
        label: "POST /api/local-computer/remove",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("local-computer"), Seg::Lit("remove")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.post_local_computer_action(&req, "remove")),
    },
    RouteSpec {
        label: "POST /api/local-computer/screenshot",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("local-computer"), Seg::Lit("screenshot")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, _| app.post_local_computer_screenshot()),
    },
    // Per-Bot Local Computer (`server/routes/computers.ts:353-469`)
    RouteSpec {
        label: "GET /api/bots/{id}/local-computer",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("local-computer")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.get_bot_local_computer(&req, p[0])),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/local-computer/run",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("local-computer"),
            Seg::Lit("run"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_bot_local_computer_action(&req, p[0], "run")
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/local-computer/start",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("local-computer"),
            Seg::Lit("start"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_bot_local_computer_action(&req, p[0], "start")
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/local-computer/stop",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("local-computer"),
            Seg::Lit("stop"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_bot_local_computer_action(&req, p[0], "stop")
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/local-computer/remove",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("local-computer"),
            Seg::Lit("remove"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_bot_local_computer_action(&req, p[0], "remove")
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/local-computer/screenshot",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("local-computer"),
            Seg::Lit("screenshot"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_bot_local_computer_screenshot(&req, p[0])
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/local-computer/join",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("local-computer"),
            Seg::Lit("join"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.post_bot_local_computer_join(&req, p[0])),
    },
    // Bot Cloud / VPS Computer (`server/index.ts:14854-15052`) & Recovery (`cloud-computer-recovery.ts`)
    RouteSpec {
        label: "GET /api/bots/{id}/computer",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("computer")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.get_bot_computer(&req, p[0])),
    },
    RouteSpec {
        label: "ANY /api/bots/{id}/computer/control",
        method: None,
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("computer"),
            Seg::Lit("control"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.handle_bot_computer_control(&req, p[0])),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/computer/viewer-close",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("computer"),
            Seg::Lit("viewer-close"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.post_bot_computer_viewer_close(&req, p[0])),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/computer/provision",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("computer"),
            Seg::Lit("provision"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_bot_computer_action(&req, p[0], "provision")
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/computer/join",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("computer"),
            Seg::Lit("join"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.post_bot_computer_action(&req, p[0], "join")),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/computer/sleep",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("computer"),
            Seg::Lit("sleep"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_bot_computer_action(&req, p[0], "sleep")
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/computer/exec",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("computer"),
            Seg::Lit("exec"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.post_bot_computer_action(&req, p[0], "exec")),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/computer/screenshot",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("computer"),
            Seg::Lit("screenshot"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_bot_computer_action(&req, p[0], "screenshot")
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/computer/remove",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("computer"),
            Seg::Lit("remove"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_bot_computer_action(&req, p[0], "remove")
        }),
    },
    // F21 Cloud Computer Recovery (`server/routes/cloud-computer-recovery.ts`)
    RouteSpec {
        label: "GET /api/bots/{id}/computer/recovery",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("computer"),
            Seg::Lit("recovery"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, p| app.get_bot_computer_recovery(p[0])),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/computer/recovery",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("computer"),
            Seg::Lit("recovery"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.post_bot_computer_recovery(&req, p[0])),
    },
    // Desktop shared computer screen lease (`server/index.ts:12658-12671`)
    RouteSpec {
        label: "POST /api/desktop/shared-computer-control",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("desktop"), Seg::Lit("shared-computer-control")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.post_desktop_shared_computer_control(&req)),
    },
    // F21 Desktop Viewer (`server/routes/desktop-viewer.ts`)
    RouteSpec {
        label: "ANY /api/desktop-viewer/*",
        method: None,
        pattern: RoutePattern::Prefix("/api/desktop-viewer/"),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_desktop_viewer(&req)),
    },
];

// ---------------------------------------------------------------------------
// Response & Query Helpers
// ---------------------------------------------------------------------------

fn json_no_store(status: u16, body: &Value) -> Answer {
    Answer::Bytes {
        status,
        headers: vec![
            ("cache-control".to_owned(), PRIVATE_NO_STORE.to_owned()),
            ("content-type".to_owned(), "application/json".to_owned()),
        ],
        body: stringify_raw(body).into_bytes(),
    }
}

fn refuse_no_store(status: u16, message: &str) -> Answer {
    json_no_store(status, &json!({ "error": message }))
}

fn is_json_content_type(content_type: Option<&str>) -> bool {
    content_type
        .unwrap_or("")
        .to_ascii_lowercase()
        .starts_with("application/json")
}

fn has_param(query: &str, name: &str) -> bool {
    url::form_urlencoded::parse(query.as_bytes()).any(|(key, _)| key == name)
}

fn is_bearer_session(req: &Incoming<'_>) -> bool {
    if !req.is_paired_session {
        return false;
    }
    let Some(auth) = req.authorization.as_deref() else {
        return false;
    };
    let trimmed = trim(auth);
    if trimmed.len() < 7 || !trimmed[..6].eq_ignore_ascii_case("bearer") {
        return false;
    }
    let rest = &trimmed[6..];
    if !rest.starts_with(|c: char| c.is_ascii_whitespace()) {
        return false;
    }
    trim(rest).starts_with("omb_sess_")
}

struct ComputerConfig {
    cfg: Obj,
    env: HashMap<String, String>,
    boat_configured: bool,
    local_vm_mode: &'static str,
    local_vm_max_instances: usize,
    local_vm_idle_ms: i64,
    shared_computers_enabled: bool,
    built_in_browser_enabled: bool,
}

impl App {
    fn computer_config(&self) -> ComputerConfig {
        let (cfg, env) = {
            let cfg_state = self.app_config();
            let voice = self.voice();
            let cfg = cfg_state.load_effective_config(&voice);
            let env = cfg_state.env().clone();
            (cfg, env)
        };
        let boat_token = cfg
            .get("box")
            .and_then(Value::as_object)
            .and_then(|b| get_str(b, "token"))
            .map(trim)
            .filter(|s| !s.is_empty());
        let boat_included = env
            .get("OMB_CLOUD_BOAT_URL")
            .map(|s| trim(s))
            .is_some_and(|s| !s.is_empty())
            && env
                .get("OMB_CLOUD_BOAT_TOKEN")
                .map(|s| trim(s))
                .is_some_and(|s| !s.is_empty());
        let boat_configured = boat_token.is_some() || boat_included;

        let lvm = cfg.get("localVm").and_then(Value::as_object);
        let local_vm_mode = match lvm.and_then(|v| get_str(v, "mode")) {
            Some("per-bot") => "per-bot",
            Some("pool") => "pool",
            _ => DEFAULT_LOCAL_VM_MODE,
        };
        let local_vm_max_instances = lvm
            .and_then(|v| v.get("maxInstances"))
            .and_then(Value::as_i64)
            .filter(|n| (1..=8).contains(n))
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_LOCAL_VM_MAX_INSTANCES);
        let idle_minutes = lvm
            .and_then(|v| v.get("idleTimeoutMinutes"))
            .and_then(Value::as_i64)
            .filter(|n| (5..=1_440).contains(n))
            .unwrap_or(DEFAULT_LOCAL_VM_IDLE_TIMEOUT_MINUTES);
        let feat = cfg.get("features").and_then(Value::as_object);
        let shared_computers_enabled = feat
            .and_then(|f| f.get("sharedComputers"))
            .and_then(Value::as_bool)
            == Some(true);
        let built_in_browser_enabled =
            feat.and_then(|f| f.get("browser")).and_then(Value::as_bool) != Some(false);

        ComputerConfig {
            cfg,
            env,
            boat_configured,
            local_vm_mode,
            local_vm_max_instances,
            local_vm_idle_ms: idle_minutes * 60_000,
            shared_computers_enabled,
            built_in_browser_enabled,
        }
    }

    fn local_vm_target_for_bot(&self, mode: &str, bot_id: &str) -> LocalVmTarget {
        if mode == "per-bot" {
            per_bot_local_vm_target(self.data_dir(), bot_id)
        } else {
            shared_local_vm_target(self.data_dir())
        }
    }

    fn local_vm_target_for_status(&self, mode: &str, bot_id: &str) -> LocalVmTarget {
        if mode == "pool" {
            pool_local_vm_target(self.data_dir(), 0)
        } else {
            self.local_vm_target_for_bot(mode, bot_id)
        }
    }

    fn preview_bot(&self, store: &Store, bot_id: &str, query: &str) -> Result<Obj, Answer> {
        let thread_id = param(query, "threadId").filter(|s| !s.is_empty());
        if let Some(tid) = thread_id {
            store
                .project_bot_for_task(bot_id, &tid)
                .ok_or_else(|| refuse(404, "no such task"))
        } else {
            store
                .bot(bot_id)
                .cloned()
                .ok_or_else(|| refuse(404, NO_SUCH_BOT))
        }
    }

    fn bot_has_active_turn_in_store(store: &Store, bot_id: &str) -> bool {
        store.bot(bot_id).is_some_and(|b| get_bool(b, "busy"))
    }

    fn turn_surface_plan(
        &self,
        store: &Store,
        team_computers: &TeamComputers,
        ccfg: &ComputerConfig,
        bot: &Obj,
        thread_id: Option<&str>,
    ) -> Result<crate::computers::SurfacePlan, (u16, String)> {
        let inherited = team_computers.for_bot(bot)?;
        let forced_boat = inherited.is_some();
        let bot_id = get_str(bot, "id").unwrap_or("");
        let task = if forced_boat {
            None
        } else {
            thread_id.and_then(|tid| store.task_by_thread(bot_id, tid))
        };
        let is_bot_api_fenced =
            task.is_some_and(|t| get_bool(t, "botApi") && !get_bool(t, "botApiAsOwner"));
        let destination = if is_bot_api_fenced {
            Some("off")
        } else if forced_boat {
            Some("cloud")
        } else {
            get_str(bot, "computer")
        };
        let pinned = task.and_then(|t| get_str(t, "surface"));
        let instance_id = bot
            .get("modelSelection")
            .and_then(Value::as_object)
            .and_then(|m| get_str(m, "instanceId"))
            .unwrap_or("");
        let browser_mcp = self.engines.contains_key(instance_id);
        let browser_on = ccfg.built_in_browser_enabled
            && bot.get("browser").and_then(Value::as_bool) != Some(false)
            && browser_mcp;
        Ok(resolve_surface(destination, pinned, browser_on))
    }

    /// `computerPreviewSurface(bot, threadId)` (`server/index.ts:5965-5982`).
    /// Returns `Ok(surface)` or `Err(Answer)` (e.g. `503` broken registry or `501` live VPS probe).
    fn computer_preview_surface(
        &self,
        store: &Store,
        team_computers: &TeamComputers,
        ccfg: &ComputerConfig,
        bot: &Obj,
        thread_id: Option<&str>,
    ) -> Result<&'static str, Answer> {
        let plan = self
            .turn_surface_plan(store, team_computers, ccfg, bot, thread_id)
            .map_err(|(s, m)| refuse(s, &m))?;
        if let Some(comp) = plan.computer {
            return Ok(if comp == "off" && plan.browser {
                "browser"
            } else {
                comp
            });
        }
        if get_str(bot, "cloudBackend") == Some("vps") {
            if vps_ssh_alias_for_bot(&ccfg.cfg, bot).is_some() {
                return Err(Answer::NotPorted(
                    "inspecting a configured VPS host to resolve conversation preview surface is not ported"
                        .to_owned(),
                ));
            }
            return Ok("cloud");
        }
        Ok(if plan.browser { "browser" } else { "off" })
    }

    // --- SharedVmControl helpers (`server/host/shared-vm-control.ts`) ---

    fn shared_vm_on_local_vm(
        &self,
        store: &Store,
        team_computers: &TeamComputers,
        ccfg: &ComputerConfig,
        bot: &Obj,
        thread_id: Option<&str>,
    ) -> Result<bool, (u16, String)> {
        if let Some(tid) = thread_id {
            let plan = self.turn_surface_plan(store, team_computers, ccfg, bot, Some(tid))?;
            if let Some(place) = plan.computer {
                return Ok(place == "vm");
            }
        }
        let comp = get_str(bot, "computer");
        let vps = get_str(bot, "cloudBackend") == Some("vps");
        Ok(comp == Some("vm") || (comp.is_none() && !vps))
    }

    fn shared_vm_key_for(
        &self,
        store: &Store,
        team_computers: &TeamComputers,
        ccfg: &ComputerConfig,
        bot: &Obj,
        thread_id: Option<&str>,
    ) -> Result<String, (u16, String)> {
        if let Some(tc) = team_computers.for_bot(bot)? {
            return Ok(team_computer_owner(&tc.id));
        }
        let bot_id = get_str(bot, "id").unwrap_or("").to_owned();
        if ccfg.local_vm_mode == "shared"
            && self.shared_vm_on_local_vm(store, team_computers, ccfg, bot, thread_id)?
        {
            Ok(SHARED_VM_CONTROL_KEY.to_owned())
        } else {
            Ok(bot_id)
        }
    }

    fn shared_vm_bot_keys(
        &self,
        store: &Store,
        team_computers: &TeamComputers,
        ccfg: &ComputerConfig,
        bot: &Obj,
    ) -> Result<Vec<String>, (u16, String)> {
        let bot_id = get_str(bot, "id").unwrap_or("").to_owned();
        let default_key = self.shared_vm_key_for(store, team_computers, ccfg, bot, None)?;
        let mut keys = Vec::new();
        let mut seen = HashSet::new();
        for k in [bot_id.clone(), default_key] {
            if seen.insert(k.clone()) {
                keys.push(k);
            }
        }
        let has_team = team_computers.for_bot(bot)?.is_some();
        let comp = get_str(bot, "computer");
        if ccfg.local_vm_mode == "shared" && !has_team && comp != Some("off") {
            let tasks_use_vm = bot
                .get("tasks")
                .and_then(Value::as_array)
                .is_some_and(|tasks| {
                    tasks.iter().filter_map(Value::as_object).any(|task| {
                        let surface = get_str(task, "surface");
                        surface == Some("vm") || (surface.is_none() && comp.is_none())
                    })
                });
            if tasks_use_vm && seen.insert(SHARED_VM_CONTROL_KEY.to_owned()) {
                keys.push(SHARED_VM_CONTROL_KEY.to_owned());
            }
        }
        Ok(keys)
    }

    fn merge_control_snapshots(ctrl: &mut ComputerControl, keys: &[String]) -> ControlSnapshot {
        let snaps: Vec<ControlSnapshot> = keys.iter().map(|k| ctrl.snapshot(k)).collect();
        let held = snaps.iter().find(|s| s.held);
        let pleading = snaps.iter().find(|s| s.help_reason.is_some());
        match held {
            None => pleading
                .cloned()
                .or_else(|| snaps.into_iter().next())
                .unwrap_or_else(ControlSnapshot::none),
            Some(h) => {
                if let Some(p) = pleading
                    && h.help_reason.is_none()
                {
                    ControlSnapshot {
                        held: h.held,
                        help_reason: p.help_reason.clone(),
                        held_since_ms: h.held_since_ms,
                        help: p.help.clone(),
                    }
                } else {
                    h.clone()
                }
            }
        }
    }

    fn shared_vm_bot_snapshot(
        &self,
        store: &Store,
        team_computers: &TeamComputers,
        ctrl: &mut ComputerControl,
        ccfg: &ComputerConfig,
        bot_id: &str,
    ) -> Result<ControlSnapshot, (u16, String)> {
        if let Some(bot) = store.bot(bot_id) {
            let keys = self.shared_vm_bot_keys(store, team_computers, ccfg, bot)?;
            Ok(Self::merge_control_snapshots(ctrl, &keys))
        } else {
            Ok(ctrl.snapshot(bot_id))
        }
    }

    fn shared_vm_hold_key(
        &self,
        store: &Store,
        team_computers: &TeamComputers,
        ccfg: &ComputerConfig,
        bot: &Obj,
        thread_id: Option<&str>,
        target: Option<&str>,
    ) -> Result<Option<String>, (u16, String)> {
        let Some(target) = target else {
            return Ok(Some(self.shared_vm_key_for(
                store,
                team_computers,
                ccfg,
                bot,
                thread_id,
            )?));
        };
        let bot_id = get_str(bot, "id").unwrap_or("").to_owned();
        if target != SHARED_VM_VIEWER {
            return Ok(Some(bot_id));
        }
        let Some(tid) = thread_id else {
            let key = self.shared_vm_key_for(store, team_computers, ccfg, bot, None)?;
            return Ok((key == SHARED_VM_CONTROL_KEY).then_some(SHARED_VM_CONTROL_KEY.to_owned()));
        };
        let has_team = team_computers.for_bot(bot)?.is_some();
        let plan = self.turn_surface_plan(store, team_computers, ccfg, bot, Some(tid))?;
        let allowed = ccfg.local_vm_mode == "shared"
            && !has_team
            && matches!(plan.computer, None | Some("vm"));
        Ok(allowed.then_some(SHARED_VM_CONTROL_KEY.to_owned()))
    }

    fn shared_vm_lease_key(
        &self,
        store: &Store,
        team_computers: &TeamComputers,
        ccfg: &ComputerConfig,
        bot: &Obj,
        thread_id: Option<&str>,
    ) -> Result<String, (u16, String)> {
        if ccfg.local_vm_mode == "shared" {
            Ok(SHARED_VM_CONTROL_KEY.to_owned())
        } else {
            self.shared_vm_key_for(store, team_computers, ccfg, bot, thread_id)
        }
    }

    fn resolve_lease_holder(ctrl: &mut ComputerControl, key: String, lease: &str) -> String {
        if ctrl.owns_lease(&key, lease) {
            key
        } else {
            ctrl.held_by(lease).unwrap_or(key)
        }
    }

    fn shared_vm_members_of(
        &self,
        store: &Store,
        team_computers: &TeamComputers,
        ccfg: &ComputerConfig,
        key: &str,
    ) -> Vec<String> {
        let is_shared = key == SHARED_VM_CONTROL_KEY || key.starts_with("computer_");
        if key == SHARED_VM_CONTROL_KEY && ccfg.local_vm_mode != "shared" {
            return store
                .bots
                .iter()
                .filter_map(|b| get_str(b, "id").map(str::to_owned))
                .collect();
        }
        if is_shared {
            let mut members = Vec::new();
            for bot in &store.bots {
                if let Ok(keys) = self.shared_vm_bot_keys(store, team_computers, ccfg, bot)
                    && keys.iter().any(|k| k == key)
                    && let Some(id) = get_str(bot, "id")
                {
                    members.push(id.to_owned());
                }
            }
            return members;
        }
        vec![key.to_owned()]
    }

    fn announce_control_change(
        &self,
        store: &Store,
        team_computers: &TeamComputers,
        ctrl: &mut ComputerControl,
        ccfg: &ComputerConfig,
        key: &str,
    ) {
        let members = self.shared_vm_members_of(store, team_computers, ccfg, key);
        for bot_id in members {
            let Ok(snap) = self.shared_vm_bot_snapshot(store, team_computers, ctrl, ccfg, &bot_id)
            else {
                continue;
            };
            let mut frame = Obj::new();
            frame.insert("kind".into(), Value::String("computer-control".to_owned()));
            frame.insert("botId".into(), Value::String(bot_id));
            frame.insert("held".into(), Value::Bool(snap.held));
            frame.insert(
                "helpReason".into(),
                match snap.help_reason {
                    Some(reason) => Value::String(reason),
                    None => Value::Null,
                },
            );
            if let Some(help) = snap.help {
                frame.insert("help".into(), help);
            }
            store.broadcast(Value::Object(frame));
        }
    }

    fn team_computer_in_use(
        store: &Store,
        ctrl: &mut ComputerControl,
        computer: &TeamComputerRecord,
    ) -> bool {
        if ctrl.snapshot(&team_computer_owner(&computer.id)).held {
            return true;
        }
        let Some(section) = computer.section.as_deref() else {
            return false;
        };
        store.bots.iter().any(|bot| {
            section_key(get_str(bot, "section")) == section
                && get_str(bot, "id").is_some_and(|bot_id| {
                    Self::bot_has_active_turn_in_store(store, bot_id) || ctrl.snapshot(bot_id).held
                })
        })
    }

    // -----------------------------------------------------------------------
    // 1. Team Computers (`/api/team-computers*`)
    // -----------------------------------------------------------------------

    fn handle_team_computers(
        &self,
        req: &Incoming<'_>,
        computer_id: Option<&str>,
        action: Option<&str>,
    ) -> Answer {
        let ccfg = self.computer_config();

        // `GET /api/team-computers`
        if computer_id.is_none() && req.method == "GET" {
            let entries = {
                let tc = self.team_computers();
                match tc.list() {
                    Ok(entries) => entries,
                    Err((status, msg)) => return refuse_no_store(status, &msg),
                }
            };
            if ccfg.boat_configured {
                return Answer::NotPorted(
                    "listing Boat cloud computers for team computers (GET /api/team-computers with Boat configured) is not ported"
                        .to_owned(),
                );
            }
            let mut ctrl = self.computer_control();
            let computers: Vec<Value> = entries
                .iter()
                .map(|entry| {
                    let owner = team_computer_owner(&entry.id);
                    let mut item = Obj::new();
                    item.insert("id".into(), Value::String(entry.id.clone()));
                    item.insert("name".into(), Value::String(entry.name.clone()));
                    item.insert(
                        "section".into(),
                        match &entry.section {
                            Some(s) => Value::String(s.clone()),
                            None => Value::Null,
                        },
                    );
                    item.insert("held".into(), Value::Bool(ctrl.snapshot(&owner).held));
                    item.insert("state".into(), Value::String("unavailable".to_owned()));
                    if let Some(problem) = &entry.problem {
                        item.insert("problem".into(), Value::String(problem.clone()));
                    }
                    Value::Object(item)
                })
                .collect();
            let mut payload = Obj::new();
            payload.insert("configured".into(), Value::Bool(false));
            payload.insert("computers".into(), Value::Array(computers));
            return json_no_store(200, &Value::Object(payload));
        }

        // Look up team computer when an id segment is present.
        let found = if let Some(id) = computer_id {
            let tc = self.team_computers();
            match tc.get(id) {
                Ok(Some(rec)) => Some(rec),
                Ok(None) => return refuse(404, "No such team computer"),
                Err((status, msg)) => return refuse(status, &msg),
            }
        } else {
            None
        };

        if req.method == "GET" {
            if action == Some("control")
                && let Some(rec) = found
            {
                let snap = self
                    .computer_control()
                    .snapshot(&team_computer_owner(&rec.id));
                return json_answer(200, Value::Object(snap.to_json_obj()));
            }
            return refuse(404, "unknown team computer action");
        }

        if !is_json_content_type(req.content_type.as_deref()) {
            return refuse(415, "content-type must be application/json");
        }
        let body = match read_body(req.body_slice()) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        if req.is_paired_session && req.session_live.as_ref().is_some_and(|live| !live()) {
            return refuse(401, "Your session ended; sign in again");
        }

        // `POST /api/team-computers/:id/control`
        if req.method == "POST"
            && action == Some("control")
            && let Some(rec) = found
        {
            let Some((ctrl_action, lease_id)) = parse_team_control_body(&body) else {
                return refuse(
                    400,
                    "Choose take or release with a valid optional controlLeaseId",
                );
            };
            let key = team_computer_owner(&rec.id);
            let store = self.store();
            let tc = self.team_computers();
            let mut ctrl = self.computer_control();
            if let Some(lease_id) = lease_id {
                if ctrl_action == "take" {
                    let (snap, owned, acquired, changed) =
                        ctrl.acquire_lease(&key, &lease_id, false);
                    if changed {
                        self.announce_control_change(&store, &tc, &mut ctrl, &ccfg, &key);
                    }
                    let snap_val = Value::Object(snap.to_json_obj());
                    let mut out = snap.to_json_obj();
                    out.insert("snapshot".into(), snap_val);
                    out.insert("owned".into(), Value::Bool(owned));
                    out.insert("acquired".into(), Value::Bool(acquired));
                    return json_answer(200, Value::Object(out));
                } else {
                    let (snap, released, changed) = ctrl.release_lease(&key, &lease_id);
                    if changed {
                        self.announce_control_change(&store, &tc, &mut ctrl, &ccfg, &key);
                    }
                    let snap_val = Value::Object(snap.to_json_obj());
                    let mut out = snap.to_json_obj();
                    out.insert("snapshot".into(), snap_val);
                    out.insert("released".into(), Value::Bool(released));
                    return json_answer(200, Value::Object(out));
                }
            }
            let (snap, changed) = if ctrl_action == "take" {
                ctrl.take(&key)
            } else {
                ctrl.release(&key)
            };
            if changed {
                self.announce_control_change(&store, &tc, &mut ctrl, &ccfg, &key);
            }
            return json_answer(200, Value::Object(snap.to_json_obj()));
        }

        // `PATCH /api/team-computers/:id`
        if req.method == "PATCH"
            && action.is_none()
            && let Some(rec) = found
        {
            let Some(section) = parse_team_computer_assignment(&body) else {
                return refuse(
                    400,
                    "Confirm shared desktop access with section and acknowledgeSharedAccess: true",
                );
            };
            let store = self.store();
            let mut tc = self.team_computers();
            let mut ctrl = self.computer_control();
            if let Some(sec) = section.as_deref() {
                if !sec.is_empty() && !store.sections().iter().any(|s| s == sec) {
                    return refuse(404, "Create the team before assigning a computer");
                }
                let target_busy = store.bots.iter().any(|bot| {
                    section_key(get_str(bot, "section")) == sec
                        && get_str(bot, "id").is_some_and(|bot_id| {
                            Self::bot_has_active_turn_in_store(&store, bot_id)
                                || self
                                    .shared_vm_bot_snapshot(&store, &tc, &mut ctrl, &ccfg, bot_id)
                                    .is_ok_and(|s| s.held)
                        })
                });
                if target_busy {
                    return refuse(
                        409,
                        "Stop the target team's work and release computer control before assigning this computer",
                    );
                }
            }
            if Self::team_computer_in_use(&store, &mut ctrl, &rec) {
                return refuse(
                    409,
                    "This team computer is in use; stop the team's work and release computer control first",
                );
            }
            if section.is_some() {
                return Answer::NotPorted(
                    "verifying a team computer on boat.dev before team assignment (PATCH /api/team-computers/{id}) is not ported"
                        .to_owned(),
                );
            }
            return match tc.assign(&rec.id, None) {
                Ok(_) => json_answer(200, json!({ "ok": true })),
                Err((status, msg)) => refuse(status, &msg),
            };
        }

        // `POST /api/team-computers`
        if req.method == "POST" && computer_id.is_none() {
            if parse_team_computer_create(&body).is_none() {
                return refuse(
                    400,
                    "Provide requestId (UUID), a name, and acknowledgeCost: true to create a paid cloud computer",
                );
            }
            if !ccfg.boat_configured {
                return refuse(
                    409,
                    "Configure Boat in Settings before creating a cloud computer",
                );
            }
            return Answer::NotPorted(
                "provisioning a paid Boat cloud computer (POST /api/team-computers) is not ported"
                    .to_owned(),
            );
        }

        // `POST /api/team-computers/:id/(provision|join|sleep)`
        if req.method == "POST"
            && let (Some(rec), Some(act)) = (found, action)
            && act != "control"
        {
            if act == "provision"
                && body.as_object().and_then(|o| o.get("acknowledgeCost"))
                    != Some(&Value::Bool(true))
            {
                return refuse(
                    400,
                    "Confirm cloud computer creation or wake costs with acknowledgeCost: true",
                );
            }
            let key = team_computer_owner(&rec.id);
            if act == "join" {
                if !self.computer_control().snapshot(&key).held {
                    return refuse(409, "Take control before opening this shared desktop");
                }
                return Answer::NotPorted(
                    "joining a team cloud computer on boat.dev (POST /api/team-computers/{id}/join) is not ported"
                        .to_owned(),
                );
            }
            {
                let store = self.store();
                let mut ctrl = self.computer_control();
                if Self::team_computer_in_use(&store, &mut ctrl, &rec) {
                    return refuse(
                        409,
                        "This team computer is in use; stop the team's work and release computer control first",
                    );
                }
            }
            if act == "provision" {
                if !ccfg.boat_configured {
                    let msg = "Boat is not configured — add its API key in Settings → AI → Other services";
                    let _ = self.team_computers().set_problem(&rec.id, Some(msg));
                    return refuse(500, msg);
                }
                return Answer::NotPorted(
                    "provisioning a team cloud computer on boat.dev (POST /api/team-computers/{id}/provision) is not ported"
                        .to_owned(),
                );
            }
            return Answer::NotPorted(
                "sleeping a team cloud computer on boat.dev (POST /api/team-computers/{id}/sleep) is not ported"
                    .to_owned(),
            );
        }

        refuse(405, "method not allowed")
    }

    // -----------------------------------------------------------------------
    // 2. Boxes (`/api/computers/boxes*`)
    // -----------------------------------------------------------------------

    fn get_computers_boxes(&self) -> Answer {
        let ccfg = self.computer_config();
        if ccfg.boat_configured {
            return Answer::NotPorted(
                "listing managed Boat cloud computers (GET /api/computers/boxes with Boat configured) is not ported"
                    .to_owned(),
            );
        }
        json_no_store(
            200,
            &json!({
                "configured": false,
                "available": false,
                "problem": Value::Null,
                "instances": [],
            }),
        )
    }

    fn post_computers_box_action(&self, req: &Incoming<'_>, box_id: &str, action: &str) -> Answer {
        if !is_json_content_type(req.content_type.as_deref()) {
            return refuse(415, "content-type must be application/json");
        }
        let body = match read_body(req.body_slice()) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let ccfg = self.computer_config();
        if action == "delete" {
            let confirm_ok = body
                .as_object()
                .and_then(|o| o.get("confirmName"))
                .and_then(Value::as_str)
                .is_some_and(|s| utf16_len(s) <= 100);
            if !confirm_ok {
                return refuse(
                    400,
                    "confirmName must be the cloud computer name shown in Settings",
                );
            }
        }
        match has_recorded_boat_deletion(self.data_dir(), box_id) {
            Err((status, msg)) => return refuse(status, &msg),
            Ok(true) => {
                if action == "sleep" {
                    return refuse(
                        409,
                        "this cloud computer is being deleted — wait for it to finish, or retry Delete if it needs attention",
                    );
                }
                return Answer::NotPorted(
                    "reconciling a recorded Boat cloud computer deletion (POST /api/computers/boxes/{id}/delete) is not ported"
                        .to_owned(),
                );
            }
            Ok(false) => {}
        }
        if !ccfg.boat_configured {
            return refuse(
                409,
                "Boat is not configured — add its API key in Settings → AI → Other services",
            );
        }
        Answer::NotPorted(format!(
            "running Boat cloud computer action {action} (POST /api/computers/boxes/{{id}}/{action}) is not ported"
        ))
    }

    // -----------------------------------------------------------------------
    // 3. Computer Frames (`GET /api/computers/frames`)
    // -----------------------------------------------------------------------

    fn get_computers_frames(&self) -> Answer {
        let ccfg = self.computer_config();
        if ccfg.boat_configured {
            return Answer::NotPorted(
                "fetching live Boat cloud computer frames (GET /api/computers/frames with Boat configured) is not ported"
                    .to_owned(),
            );
        }
        let store = self.store();
        let tc = self.team_computers();
        let entries = match tc.list() {
            Ok(entries) => entries,
            Err((status, msg)) => return refuse_no_store(status, &msg),
        };
        let computers = map_computers_unconfigured(&store.bots, &entries);
        let mut payload = Obj::new();
        payload.insert("configured".into(), Value::Bool(false));
        payload.insert("available".into(), Value::Bool(false));
        payload.insert("now".into(), json!(now_ms()));
        payload.insert("computers".into(), Value::Array(computers));
        json_no_store(200, &Value::Object(payload))
    }

    // -----------------------------------------------------------------------
    // 4. VPS (`/api/computers/vps*`)
    // -----------------------------------------------------------------------

    fn get_computers_vps(&self) -> Answer {
        let ccfg = self.computer_config();
        let aliases = {
            let store = self.store();
            vps_aliases_in_play(&ccfg.cfg, &store.bots)
        };
        if !aliases.is_empty() {
            return Answer::NotPorted(
                "listing managed VPS computers over SSH (GET /api/computers/vps with VPS aliases configured) is not ported"
                    .to_owned(),
            );
        }
        let mut payload = Obj::new();
        payload.insert("configured".into(), Value::Bool(false));
        payload.insert("available".into(), Value::Bool(false));
        payload.insert("vpsAliases".into(), Value::Array(Vec::new()));
        payload.insert("problem".into(), Value::Null);
        payload.insert("instances".into(), Value::Array(Vec::new()));
        json_no_store(200, &Value::Object(payload))
    }

    fn post_computers_vps_remove(&self, req: &Incoming<'_>, container_name: &str) -> Answer {
        if !is_json_content_type(req.content_type.as_deref()) {
            return refuse(415, "content-type must be application/json");
        }
        let body = match read_body(req.body_slice()) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let confirm_ok = body
            .as_object()
            .and_then(|o| o.get("confirmName"))
            .and_then(Value::as_str)
            .is_some_and(|s| utf16_len(s) <= 100);
        if !confirm_ok {
            return refuse(
                400,
                "confirmName must be the VPS computer name shown in Settings",
            );
        }
        let ccfg = self.computer_config();
        let explicit_alias = match body.as_object().and_then(|o| o.get("alias")) {
            None => None,
            Some(val) => {
                let Some(s) = val.as_str().filter(|s| is_valid_ssh_alias(s)) else {
                    return refuse(400, "alias must be a simple SSH config alias");
                };
                Some(s.to_owned())
            }
        };
        {
            let store = self.store();
            let in_play = vps_aliases_in_play(&ccfg.cfg, &store.bots);
            if let Some(alias) = explicit_alias.as_deref()
                && !in_play.iter().any(|candidate| candidate == alias)
            {
                return refuse(
                    400,
                    "alias must be the default server or a bot's own SSH alias",
                );
            }
            if let Some(owner_bot) = store.bots.iter().find(|b| {
                get_str(b, "id").is_some_and(|id| vps_container_name(id) == container_name)
            }) && let Some(owner_id) = get_str(owner_bot, "id")
            {
                let tc = self.team_computers();
                let mut ctrl = self.computer_control();
                let held = self
                    .shared_vm_bot_snapshot(&store, &tc, &mut ctrl, &ccfg, owner_id)
                    .is_ok_and(|s| s.held);
                if Self::bot_has_active_turn_in_store(&store, owner_id) || held {
                    return refuse(
                        409,
                        "this VPS computer is in use — stop its bot's work first",
                    );
                }
            }
        }
        let effective_alias = explicit_alias.or_else(|| vps_ssh_alias_from_cfg(&ccfg.cfg));
        if effective_alias.is_none() {
            return refuse(
                409,
                "VPS is not configured — add an SSH config alias in Settings → AI → Other services",
            );
        }
        if !is_managed_vps_container_name(container_name) {
            return refuse(400, "invalid managed VPS computer name");
        }
        Answer::NotPorted(
            "removing a managed VPS container over SSH (POST /api/computers/vps/{id}/remove) is not ported"
                .to_owned(),
        )
    }

    // -----------------------------------------------------------------------
    // 5. Shared Local Computer (`/api/local-computer*`)
    // -----------------------------------------------------------------------

    fn get_local_computer(&self, req: &Incoming<'_>) -> Answer {
        let ccfg = self.computer_config();
        if !find_container_runtimes(&ccfg.env).is_empty() {
            return Answer::NotPorted(
                "inspecting a host Local VM container runtime (GET /api/local-computer) is not ported"
                    .to_owned(),
            );
        }
        let target = shared_local_vm_target(self.data_dir());
        json_answer(
            200,
            local_vm_payload_no_runtime(
                &target,
                req.is_paired_session,
                ccfg.local_vm_idle_ms,
                ccfg.local_vm_mode,
                ccfg.local_vm_max_instances,
            ),
        )
    }

    fn get_local_computer_instances(&self) -> Answer {
        let ccfg = self.computer_config();
        if !find_container_runtimes(&ccfg.env).is_empty() {
            return Answer::NotPorted(
                "listing host Local VM container instances (GET /api/local-computer/instances) is not ported"
                    .to_owned(),
            );
        }
        let mut payload = Obj::new();
        payload.insert("instances".into(), Value::Array(Vec::new()));
        payload.insert("maxInstances".into(), json!(ccfg.local_vm_max_instances));
        payload.insert("available".into(), Value::Bool(false));
        payload.insert(
            "problem".into(),
            Value::String("Install a supported container runtime first".to_owned()),
        );
        json_no_store(200, &Value::Object(payload))
    }

    fn post_local_computer_action(&self, req: &Incoming<'_>, action: &str) -> Answer {
        if !is_json_content_type(req.content_type.as_deref()) {
            return refuse(415, "content-type must be application/json");
        }
        let ccfg = self.computer_config();
        if ccfg.local_vm_mode == "per-bot" && action == "run" {
            return refuse(
                409,
                "Per-bot mode creates each desktop from that bot's Computer panel",
            );
        }
        if ccfg.local_vm_mode == "pool" && action == "run" {
            return refuse(
                409,
                "Pool mode creates its desktops automatically from conversation turns",
            );
        }
        if !find_container_runtimes(&ccfg.env).is_empty() {
            return Answer::NotPorted(format!(
                "running a Local VM container action (POST /api/local-computer/{action}) is not ported"
            ));
        }
        refuse(409, "Install a supported container runtime first")
    }

    fn post_local_computer_screenshot(&self) -> Answer {
        let ccfg = self.computer_config();
        if !find_container_runtimes(&ccfg.env).is_empty() {
            return Answer::NotPorted(
                "capturing a Local VM screenshot (POST /api/local-computer/screenshot) is not ported"
                    .to_owned(),
            );
        }
        refuse_no_store(409, "Install a supported container runtime first")
    }

    // -----------------------------------------------------------------------
    // 6. Per-Bot Local Computer (`/api/bots/{id}/local-computer*`)
    // -----------------------------------------------------------------------

    fn get_bot_local_computer(&self, req: &Incoming<'_>, bot_id: &str) -> Answer {
        let ccfg = self.computer_config();
        let bot = {
            let store = self.store();
            match self.preview_bot(&store, bot_id, req.query) {
                Ok(bot) => bot,
                Err(answer) => return answer,
            }
        };
        if !find_container_runtimes(&ccfg.env).is_empty() {
            return Answer::NotPorted(
                "inspecting a bot's Local VM container runtime (GET /api/bots/{id}/local-computer) is not ported"
                    .to_owned(),
            );
        }
        let id = get_str(&bot, "id").unwrap_or(bot_id);
        let target = self.local_vm_target_for_status(ccfg.local_vm_mode, id);
        json_answer(
            200,
            local_vm_payload_no_runtime(
                &target,
                req.is_paired_session,
                ccfg.local_vm_idle_ms,
                ccfg.local_vm_mode,
                ccfg.local_vm_max_instances,
            ),
        )
    }

    fn post_bot_local_computer_action(
        &self,
        req: &Incoming<'_>,
        bot_id: &str,
        action: &str,
    ) -> Answer {
        if !is_json_content_type(req.content_type.as_deref()) {
            return refuse(415, "content-type must be application/json");
        }
        let bot_exists = self.store().bot(bot_id).is_some();
        if !bot_exists {
            return refuse(404, NO_SUCH_BOT);
        }
        let ccfg = self.computer_config();
        let target = self.local_vm_target_for_bot(ccfg.local_vm_mode, bot_id);
        if target.key == "shared" {
            return refuse(
                409,
                "Shared mode manages this desktop in Settings → Desktops & browser",
            );
        }
        if !find_container_runtimes(&ccfg.env).is_empty() {
            return Answer::NotPorted(format!(
                "running a per-bot Local VM action (POST /api/bots/{{id}}/local-computer/{action}) is not ported"
            ));
        }
        refuse(409, "Install a supported container runtime first")
    }

    fn post_bot_local_computer_screenshot(&self, req: &Incoming<'_>, bot_id: &str) -> Answer {
        let ccfg = self.computer_config();
        let store = self.store();
        let bot = match self.preview_bot(&store, bot_id, req.query) {
            Ok(bot) => bot,
            Err(answer) => return answer,
        };
        if has_param(req.query, "threadId") {
            let tc = self.team_computers();
            let surface = match self.computer_preview_surface(
                &store,
                &tc,
                &ccfg,
                &bot,
                get_str(&bot, "threadId"),
            ) {
                Ok(surface) => surface,
                Err(answer) => return answer,
            };
            if surface != "vm" {
                return refuse(409, "This conversation is not using the Local VM");
            }
        }
        drop(store);
        if !find_container_runtimes(&ccfg.env).is_empty() {
            return Answer::NotPorted(
                "capturing a bot Local VM screenshot (POST /api/bots/{id}/local-computer/screenshot) is not ported"
                    .to_owned(),
            );
        }
        refuse_no_store(409, "Install a supported container runtime first")
    }

    fn post_bot_local_computer_join(&self, req: &Incoming<'_>, bot_id: &str) -> Answer {
        if !is_json_content_type(req.content_type.as_deref()) {
            return refuse(415, "content-type must be application/json");
        }
        let ccfg = self.computer_config();
        let store = self.store();
        let bot = match self.preview_bot(&store, bot_id, req.query) {
            Ok(bot) => bot,
            Err(answer) => return answer,
        };
        let thread_id = has_param(req.query, "threadId")
            .then(|| get_str(&bot, "threadId"))
            .flatten();
        if let Some(tid) = thread_id {
            let tc = self.team_computers();
            let surface = match self.computer_preview_surface(&store, &tc, &ccfg, &bot, Some(tid)) {
                Ok(surface) => surface,
                Err(answer) => return answer,
            };
            if surface != "vm" {
                return refuse(409, "This conversation is not using the Local VM");
            }
        }
        if ccfg.local_vm_mode == "pool" {
            return refuse(
                409,
                "Phone control is not available in pool mode. Select shared or per-bot mode in Settings → Desktops & browser.",
            );
        }
        let Some(lease_id) = param(req.query, "controlLeaseId").filter(|s| is_control_lease_id(s))
        else {
            return refuse(400, "controlLeaseId is required");
        };
        let id = get_str(&bot, "id").unwrap_or(bot_id);
        let lease_ok = {
            let tc = self.team_computers();
            let lease_key = match self.shared_vm_lease_key(&store, &tc, &ccfg, &bot, thread_id) {
                Ok(key) => key,
                Err((status, msg)) => return refuse(status, &msg),
            };
            store.bot(id).is_some() && self.computer_control().beat(&lease_key, &lease_id)
        };
        if !lease_ok {
            return refuse(409, "Take control of this computer first");
        }
        drop(store);
        if !find_container_runtimes(&ccfg.env).is_empty() {
            return Answer::NotPorted(
                "joining a bot Local VM desktop (POST /api/bots/{id}/local-computer/join) is not ported"
                    .to_owned(),
            );
        }
        refuse(409, "Install a supported container runtime first")
    }

    // -----------------------------------------------------------------------
    // 7. Bot Cloud / VPS Computer (`/api/bots/{id}/computer*`)
    // -----------------------------------------------------------------------

    fn get_bot_computer(&self, req: &Incoming<'_>, bot_id: &str) -> Answer {
        let ccfg = self.computer_config();
        let store = self.store();
        let bot = match self.preview_bot(&store, bot_id, req.query) {
            Ok(bot) => bot,
            Err(answer) => return answer,
        };
        let tc = self.team_computers();
        let surface = if has_param(req.query, "threadId") {
            match self.computer_preview_surface(&store, &tc, &ccfg, &bot, get_str(&bot, "threadId"))
            {
                Ok(surface) => surface,
                Err(answer) => return answer,
            }
        } else {
            "cloud"
        };
        let is_vps = get_str(&bot, "cloudBackend") == Some("vps");
        let backend = if is_vps { "vps" } else { "box" };
        if surface != "cloud" {
            let mut out = Obj::new();
            out.insert("surface".into(), Value::String(surface.to_owned()));
            out.insert("configured".into(), Value::Bool(false));
            out.insert("backend".into(), Value::String(backend.to_owned()));
            return json_answer(200, Value::Object(out));
        }
        let inherited = match tc.for_bot(&bot) {
            Ok(rec) => rec,
            Err((status, msg)) => return refuse(status, &msg),
        };
        if let Some(team_comp) = inherited {
            if ccfg.boat_configured {
                return Answer::NotPorted(
                    "inspecting a team Boat cloud computer (GET /api/bots/{id}/computer) is not ported"
                        .to_owned(),
                );
            }
            let mut out = Obj::new();
            out.insert("surface".into(), Value::String(surface.to_owned()));
            out.insert("backend".into(), Value::String("box".to_owned()));
            let mut tc_obj = Obj::new();
            tc_obj.insert("id".into(), Value::String(team_comp.id));
            tc_obj.insert("name".into(), Value::String(team_comp.name));
            out.insert("teamComputer".into(), Value::Object(tc_obj));
            out.insert("configured".into(), Value::Bool(false));
            out.insert("box".into(), Value::Null);
            return json_answer(200, Value::Object(out));
        }
        if is_vps {
            if vps_ssh_alias_for_bot(&ccfg.cfg, &bot).is_some() {
                return Answer::NotPorted(
                    "inspecting a bot's VPS computer over SSH (GET /api/bots/{id}/computer) is not ported"
                        .to_owned(),
                );
            }
            let id = get_str(&bot, "id").unwrap_or(bot_id);
            return json_answer(200, unconfigured_vps_bot_computer_payload(id));
        }
        if ccfg.boat_configured {
            return Answer::NotPorted(
                "inspecting a bot's Boat cloud computer (GET /api/bots/{id}/computer) is not ported"
                    .to_owned(),
            );
        }
        let mut out = Obj::new();
        out.insert("surface".into(), Value::String(surface.to_owned()));
        out.insert("backend".into(), Value::String("box".to_owned()));
        out.insert("configured".into(), Value::Bool(false));
        out.insert("box".into(), Value::Null);
        json_answer(200, Value::Object(out))
    }

    fn handle_bot_computer_control(&self, req: &Incoming<'_>, bot_id: &str) -> Answer {
        let named = param(req.query, "threadId");
        let non_empty_named = named.as_deref().filter(|s| !s.is_empty());
        let (gone, lookup_query_tid) = {
            let store = self.store();
            let gone = non_empty_named.is_some_and(|tid| {
                store.bot(bot_id).is_some() && store.project_bot_for_task(bot_id, tid).is_none()
            });
            let lookup_tid = if gone && req.method == "POST" {
                None
            } else {
                non_empty_named.map(str::to_owned)
            };
            if let Some(tid) = lookup_tid.as_deref() {
                if store.project_bot_for_task(bot_id, tid).is_none() {
                    return refuse(404, "no such task");
                }
            } else if store.bot(bot_id).is_none() {
                return refuse(404, NO_SUCH_BOT);
            }
            (gone, lookup_tid)
        };

        if req.method == "POST" && !is_json_content_type(req.content_type.as_deref()) {
            return refuse(415, "content-type must be application/json");
        }
        let body = if req.method == "POST" {
            match read_body(req.body_slice()) {
                Ok(body) => Some(body),
                Err(answer) => return answer,
            }
        } else {
            None
        };

        let ccfg = self.computer_config();
        let store = self.store();
        let bot = if let Some(tid) = lookup_query_tid.as_deref() {
            match store.project_bot_for_task(bot_id, tid) {
                Some(bot) => bot,
                None => return refuse(404, "no such task"),
            }
        } else {
            match store.bot(bot_id) {
                Some(bot) => bot.clone(),
                None => return refuse(404, NO_SUCH_BOT),
            }
        };
        let id = get_str(&bot, "id").unwrap_or(bot_id).to_owned();
        let effective_thread_id = lookup_query_tid.as_deref();

        let tc = self.team_computers();
        let mut ctrl = self.computer_control();

        if req.method == "GET" {
            let snap = match self.shared_vm_bot_snapshot(&store, &tc, &mut ctrl, &ccfg, &id) {
                Ok(snap) => snap,
                Err((status, msg)) => return refuse(status, &msg),
            };
            return json_answer(200, Value::Object(snap.to_json_obj()));
        }

        if req.method == "POST" {
            let body = body.expect("body read on POST");
            if body.is_null() {
                return refuse(500, "Cannot read properties of null (reading 'action')");
            }
            let obj = body.as_object();
            let action = match obj.and_then(|o| o.get("action")) {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
            };
            let Some(current_bot) = store.bot(&id).cloned() else {
                return refuse(404, NO_SUCH_BOT);
            };
            let control_lease_id = match obj.and_then(|o| o.get("controlLeaseId")) {
                None => None,
                Some(Value::String(s)) if is_control_lease_id(s) => Some(s.clone()),
                Some(_) => return refuse(400, "controlLeaseId is invalid"),
            };
            if gone && !(action == "release" && control_lease_id.is_some()) {
                return refuse(404, "no such task");
            }
            if action == "release"
                && let Some(lease_id) = control_lease_id.as_deref()
            {
                let key =
                    match self.shared_vm_key_for(&store, &tc, &ccfg, &bot, effective_thread_id) {
                        Ok(k) => k,
                        Err((status, msg)) => return refuse(status, &msg),
                    };
                let holder = Self::resolve_lease_holder(&mut ctrl, key, lease_id);
                let (snap, released, changed) = ctrl.release_lease(&holder, lease_id);
                if changed {
                    self.announce_control_change(&store, &tc, &mut ctrl, &ccfg, &holder);
                }
                let mut out = snap.to_json_obj();
                out.insert("released".into(), Value::Bool(released));
                return json_answer(200, Value::Object(out));
            }
            if action == "check"
                && let Some(lease_id) = control_lease_id.as_deref()
            {
                let key =
                    match self.shared_vm_key_for(&store, &tc, &ccfg, &bot, effective_thread_id) {
                        Ok(k) => k,
                        Err((status, msg)) => return refuse(status, &msg),
                    };
                let holder = Self::resolve_lease_holder(&mut ctrl, key, lease_id);
                let snap = ctrl.snapshot(&holder);
                let owned = ctrl.beat(&holder, lease_id);
                let mut out = snap.to_json_obj();
                out.insert("owned".into(), Value::Bool(owned));
                return json_answer(200, Value::Object(out));
            }
            if action != "take" && action != "release" {
                return refuse(400, "action must be take, release, or check");
            }
            let target = match obj.and_then(|o| o.get("target")) {
                None => None,
                Some(Value::String(s)) if is_desktop_viewer_target(s) => Some(s.as_str()),
                Some(_) => return refuse(400, "target is not a desktop"),
            };
            let control_key = match self.shared_vm_hold_key(
                &store,
                &tc,
                &ccfg,
                &bot,
                effective_thread_id,
                target,
            ) {
                Ok(Some(key)) => key,
                Ok(None) => return refuse(409, "This conversation does not show that desktop"),
                Err((status, msg)) => return refuse(status, &msg),
            };
            if action == "release" {
                let (snap, changed) = ctrl.release(&control_key);
                if changed {
                    self.announce_control_change(&store, &tc, &mut ctrl, &ccfg, &control_key);
                }
                return json_answer(200, Value::Object(snap.to_json_obj()));
            }
            // `action == "take"`
            let phone = if req.is_paired_session {
                is_bearer_session(req)
            } else {
                req.companion_device.is_some()
            };
            let is_vps_target = target.is_some_and(|t| t.starts_with("vps/"))
                && get_str(&current_bot, "cloudBackend") == Some("vps");
            let on_local_vm =
                match self.shared_vm_on_local_vm(&store, &tc, &ccfg, &bot, effective_thread_id) {
                    Ok(v) => v,
                    Err((status, msg)) => return refuse(status, &msg),
                };
            let phone_vm = phone
                && !is_vps_target
                && (control_key == SHARED_VM_CONTROL_KEY
                    || (control_key == id && ccfg.local_vm_mode == "per-bot" && on_local_vm));
            let Some(lease_id) = control_lease_id.as_deref() else {
                if phone_vm {
                    return refuse(
                        400,
                        "A phone's take of a Local VM needs a controlLeaseId, so its hold can lapse when the phone goes away",
                    );
                }
                let (snap, changed) = ctrl.take(&control_key);
                if changed {
                    self.announce_control_change(&store, &tc, &mut ctrl, &ccfg, &control_key);
                }
                return json_answer(200, Value::Object(snap.to_json_obj()));
            };
            let (snap, owned, acquired, changed) =
                ctrl.acquire_lease(&control_key, lease_id, phone_vm);
            if changed {
                self.announce_control_change(&store, &tc, &mut ctrl, &ccfg, &control_key);
            }
            let mut out = snap.to_json_obj();
            out.insert("owned".into(), Value::Bool(owned));
            out.insert("acquired".into(), Value::Bool(acquired));
            return json_answer(200, Value::Object(out));
        }

        refuse(405, "method not allowed")
    }

    fn post_bot_computer_viewer_close(&self, req: &Incoming<'_>, bot_id: &str) -> Answer {
        {
            let store = self.store();
            if let Err(answer) = self.preview_bot(&store, bot_id, req.query) {
                return answer;
            }
        }
        if !is_json_content_type(req.content_type.as_deref()) {
            return refuse(415, "content-type must be application/json");
        }
        // No live WebSocket viewers or SSH desktop tunnels are held in this pure-Rust port.
        json_answer(200, json!({ "closed": false }))
    }

    fn post_bot_computer_action(&self, req: &Incoming<'_>, bot_id: &str, action: &str) -> Answer {
        let preview_only = action == "screenshot" || action == "join";
        let ccfg = self.computer_config();
        let store = self.store();
        let bot = if preview_only {
            match self.preview_bot(&store, bot_id, req.query) {
                Ok(bot) => bot,
                Err(answer) => return answer,
            }
        } else {
            match store.bot(bot_id) {
                Some(bot) => bot.clone(),
                None => return refuse(404, NO_SUCH_BOT),
            }
        };
        let thread_preview = preview_only && has_param(req.query, "threadId");
        let tc = self.team_computers();
        if thread_preview {
            let surface = match self.computer_preview_surface(
                &store,
                &tc,
                &ccfg,
                &bot,
                get_str(&bot, "threadId"),
            ) {
                Ok(surface) => surface,
                Err(answer) => return answer,
            };
            if surface != "cloud" {
                return refuse(409, "This conversation is not using the cloud computer");
            }
        }
        if !is_json_content_type(req.content_type.as_deref()) {
            return refuse(415, "content-type must be application/json");
        }

        // Branch A: inherited team cloud computer
        let inherited = match tc.for_bot(&bot) {
            Ok(rec) => rec,
            Err((status, msg)) => return refuse(status, &msg),
        };
        if let Some(team_comp) = inherited {
            let key = team_computer_owner(&team_comp.id);
            if action == "provision" || action == "remove" {
                return refuse(409, "Manage this shared computer from the Team map");
            }
            if action == "exec" {
                return refuse(
                    409,
                    "Use the bot's scoped computer tools for this shared desktop",
                );
            }
            if action == "join" && !self.computer_control().snapshot(&key).held {
                return refuse(409, "Take control before opening this shared desktop");
            }
            if action == "sleep" {
                let mut ctrl = self.computer_control();
                if Self::team_computer_in_use(&store, &mut ctrl, &team_comp) {
                    return refuse(
                        409,
                        "This team computer is in use; stop the team's work and release computer control first",
                    );
                }
            }
            return Answer::NotPorted(format!(
                "running team cloud computer action {action} (POST /api/bots/{{id}}/computer/{action}) is not ported"
            ));
        }

        // Branch B: VPS backend
        if get_str(&bot, "cloudBackend") == Some("vps") {
            let alias = vps_ssh_alias_for_bot(&ccfg.cfg, &bot);
            if action == "screenshot" {
                if alias.is_none() {
                    return refuse_no_store(409, "VPS is not configured");
                }
                return Answer::NotPorted(
                    "capturing a VPS computer screenshot over SSH (POST /api/bots/{id}/computer/screenshot) is not ported"
                        .to_owned(),
                );
            }
            if action == "exec" {
                return refuse(
                    409,
                    "the VPS console is available to the bot through its scoped computer tools",
                );
            }
            if action == "provision"
                && get_str(&bot, "computer") != Some("cloud")
                && !get_bool(&bot, "autoStartVps")
            {
                return refuse(
                    409,
                    "Auto may start this VPS only after Start VPS automatically is enabled",
                );
            }
            if (action == "sleep" || action == "remove") && get_bool(&bot, "busy") {
                return refuse(
                    409,
                    "the VPS computer is being used by this bot — interrupt the turn first",
                );
            }
            if action == "join" {
                if alias.is_none() {
                    return refuse(409, "VPS is not configured");
                }
                return Answer::NotPorted(
                    "opening a VPS desktop SSH tunnel (POST /api/bots/{id}/computer/join) is not ported"
                        .to_owned(),
                );
            }
            if alias.is_none() {
                return refuse(
                    409,
                    "VPS is not configured — add an SSH config alias in Settings → AI → Other services",
                );
            }
            return Answer::NotPorted(format!(
                "running VPS computer action {action} over SSH (POST /api/bots/{{id}}/computer/{action}) is not ported"
            ));
        }

        // Branch C: Boat backend
        let active_turn = Self::bot_has_active_turn_in_store(&store, bot_id);
        if (action == "provision" || action == "sleep") && active_turn {
            return refuse(409, CLOUD_COMPUTER_BUSY_ERROR);
        }
        if action == "exec" {
            let body = match read_body(req.body_slice()) {
                Ok(body) => body,
                Err(answer) => return answer,
            };
            let command = match body.as_object().and_then(|o| o.get("command")) {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
            };
            if utf16_len(&command) > MAX_REMOTE_COMMAND_LENGTH {
                return refuse(
                    400,
                    &format!(
                        "command is too long (maximum {MAX_REMOTE_COMMAND_LENGTH} characters)"
                    ),
                );
            }
        }
        if get_str(&bot, "computer") != Some("cloud") && !thread_preview {
            return refuse(
                409,
                "Choose Cloud computer before changing or opening this cloud computer. Auto only checks existing computer state.",
            );
        }
        if action == "remove" {
            if !ccfg.boat_configured {
                return refuse(
                    409,
                    "Boat is not configured — add its API key in Settings → AI → Other services",
                );
            }
            return Answer::NotPorted(
                "resetting a bot's Boat cloud computer (POST /api/bots/{id}/computer/remove) is not ported"
                    .to_owned(),
            );
        }
        if action == "provision" {
            if !ccfg.boat_configured {
                return refuse(
                    500,
                    "Boat is not configured — add its API key in Settings → AI → Other services",
                );
            }
            return Answer::NotPorted(
                "provisioning a bot's Boat cloud computer (POST /api/bots/{id}/computer/provision) is not ported"
                    .to_owned(),
            );
        }
        Answer::NotPorted(format!(
            "contacting boat.dev for bot cloud computer action {action} (POST /api/bots/{{id}}/computer/{action}) is not ported"
        ))
    }

    // -----------------------------------------------------------------------
    // 8. F21 Cloud Computer Recovery (`/api/bots/{id}/computer/recovery`)
    // -----------------------------------------------------------------------

    fn get_bot_computer_recovery(&self, bot_id: &str) -> Answer {
        let store = self.store();
        let Some(bot) = store.bot(bot_id) else {
            return refuse(404, NO_SUCH_BOT);
        };
        if let Err((status, msg)) = self.team_computers().for_bot(bot) {
            return refuse(status, &msg);
        }
        json_no_store(
            200,
            &json!({
                "recovery": Value::Null,
                "answering": Value::Null,
                "disk": Value::Null,
            }),
        )
    }

    fn post_bot_computer_recovery(&self, req: &Incoming<'_>, bot_id: &str) -> Answer {
        let store = self.store();
        let Some(bot) = store.bot(bot_id).cloned() else {
            return refuse(404, NO_SUCH_BOT);
        };
        let inherited = match self.team_computers().for_bot(&bot) {
            Ok(rec) => rec,
            Err((status, msg)) => return refuse(status, &msg),
        };
        if !is_json_content_type(req.content_type.as_deref()) {
            return refuse(415, "content-type must be application/json");
        }
        let body = match read_body(req.body_slice()) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let action = body
            .as_object()
            .and_then(|o| o.get("action"))
            .and_then(Value::as_str);
        if !matches!(action, Some("restart" | "replace")) {
            return refuse(400, "action must be restart or replace");
        }
        if get_str(&bot, "cloudBackend") == Some("vps") {
            return refuse(409, "This bot uses a VPS, not a cloud computer.");
        }
        if inherited.is_some() {
            return refuse(409, "Manage this shared computer from the Team map");
        }
        if Self::bot_has_active_turn_in_store(&store, bot_id) {
            return refuse(
                409,
                "this bot is using its cloud computer — interrupt it first",
            );
        }
        Answer::NotPorted(format!(
            "running Boat cloud computer recovery action {} (POST /api/bots/{{id}}/computer/recovery) is not ported",
            action.unwrap_or("unknown")
        ))
    }

    // -----------------------------------------------------------------------
    // 9. Desktop Shared Computer Control (`POST /api/desktop/shared-computer-control`)
    // -----------------------------------------------------------------------

    fn post_desktop_shared_computer_control(&self, req: &Incoming<'_>) -> Answer {
        let ccfg = self.computer_config();
        if !ccfg.shared_computers_enabled && !self.desktop_managed {
            return refuse(404, &format!("no route: {} {}", req.method, req.path));
        }
        if req.is_paired_session {
            return refuse(403, "Local desktop only");
        }
        let body =
            match read_body_limited(req.body_slice(), SHARED_COMPUTER_CONTROL_BODY_LIMIT_BYTES) {
                Ok(body) => body,
                Err(answer) => return answer,
            };
        let Some(obj) = body.as_object() else {
            return refuse(400, "Invalid computer lease");
        };
        let id = obj.get("id").and_then(Value::as_str);
        let action = obj.get("action").and_then(Value::as_str);
        let (Some(id), Some(action)) = (
            id.filter(|s| is_zod_uuid(s)),
            action.filter(|a| matches!(*a, "acquire" | "release" | "renew")),
        ) else {
            return refuse(400, "Invalid computer lease");
        };
        let mut scc = self.shared_computer_control();
        match action {
            "release" => scc.release(id),
            "renew" => scc.renew(id),
            "acquire" => scc.acquire(id),
            _ => unreachable!(),
        }
        json_answer(200, json!({ "ok": true }))
    }

    // -----------------------------------------------------------------------
    // 10. F21 Desktop Viewer (`/api/desktop-viewer/*`)
    // -----------------------------------------------------------------------

    fn handle_desktop_viewer(&self, req: &Incoming<'_>) -> Answer {
        let Some((target_id, _is_ws)) = parse_desktop_viewer_route(req.path) else {
            return refuse(404, &format!("no route: {} {}", req.method, req.path));
        };
        if req.method != "GET" {
            return refuse_no_store(405, "method not allowed");
        }
        if !req.is_admin || !req.is_same_origin {
            return refuse_no_store(403, "forbidden");
        }

        let bot_id = param(req.query, "botId");
        let control_lease_id = param(req.query, "controlLeaseId");
        let thread_id = param(req.query, "threadId");
        if bot_id.is_some() != control_lease_id.is_some() {
            return refuse_no_store(400, "botId and controlLeaseId go together");
        }
        if let (Some(bid), Some(lease)) = (bot_id.as_deref(), control_lease_id.as_deref()) {
            if !is_id(bid)
                || !is_control_lease_id(lease)
                || thread_id.as_deref().is_some_and(|tid| !is_id(tid))
            {
                return refuse_no_store(400, "botId, threadId or controlLeaseId is not valid");
            }
        } else if thread_id.is_some() {
            return refuse_no_store(400, "threadId needs botId and controlLeaseId");
        }
        if bot_id.is_some() && target_id.starts_with("local/pool-") {
            return refuse_no_store(
                409,
                "Phone control is not available in pool mode. Select shared or per-bot mode in Settings → Desktops & browser.",
            );
        }

        let ccfg = self.computer_config();
        let store = self.store();
        if let (Some(bid), Some(lease)) = (bot_id.as_deref(), control_lease_id.as_deref()) {
            let Some(bot) = store.bot(bid) else {
                return refuse_no_store(409, "Take control of this computer first");
            };
            let expected_target = self.local_vm_target_for_status(ccfg.local_vm_mode, bid);
            if viewer_target_id(&expected_target.key) != target_id {
                return refuse_no_store(409, "Take control of this computer first");
            }
            let tc = self.team_computers();
            let key = match self.shared_vm_lease_key(&store, &tc, &ccfg, bot, thread_id.as_deref())
            {
                Ok(key) => key,
                Err((status, msg)) => return refuse_no_store(status, &msg),
            };
            if !self.computer_control().beat(&key, lease) {
                return refuse_no_store(409, "Take control of this computer first");
            }
        }

        // Target lookup (`server/index.ts:4591-4608`)
        if let Some(vps_bot_id) = target_id.strip_prefix("vps/") {
            let is_vps_bot = store
                .bot(vps_bot_id)
                .is_some_and(|b| get_str(b, "cloudBackend") == Some("vps"));
            if !is_vps_bot {
                return refuse_no_store(404, "Desktop not found");
            }
            // No live SSH desktop tunnel is open in this port -> 409 from `target.resolve()`.
            return refuse_no_store(
                409,
                "The desktop is not available. Open it again from OpenMausBot.",
            );
        }

        let mut known_local_targets = vec![viewer_target_id(
            &shared_local_vm_target(self.data_dir()).key,
        )];
        for bot in &store.bots {
            if let Some(id) = get_str(bot, "id") {
                known_local_targets.push(viewer_target_id(
                    &per_bot_local_vm_target(self.data_dir(), id).key,
                ));
            }
        }
        for seat in 0..ccfg.local_vm_max_instances {
            known_local_targets.push(viewer_target_id(
                &pool_local_vm_target(self.data_dir(), seat).key,
            ));
        }
        if !known_local_targets.iter().any(|known| known == target_id) {
            return refuse_no_store(404, "Desktop not found");
        }
        drop(store);

        if !find_container_runtimes(&ccfg.env).is_empty() {
            return Answer::NotPorted(
                "connecting to a host Local VM desktop viewer (GET /api/desktop-viewer/...) is not ported"
                    .to_owned(),
            );
        }
        refuse_no_store(
            409,
            "The desktop is not available. Open it again from OpenMausBot.",
        )
    }
}

fn parse_team_control_body(body: &Value) -> Option<(&'static str, Option<String>)> {
    let obj = body.as_object()?;
    for key in obj.keys() {
        if !matches!(key.as_str(), "action" | "controlLeaseId") {
            return None;
        }
    }
    let action = match obj.get("action")?.as_str()? {
        "take" => "take",
        "release" => "release",
        _ => return None,
    };
    let lease_id = match obj.get("controlLeaseId") {
        None => None,
        Some(Value::String(s)) if is_control_lease_id(s) => Some(s.clone()),
        Some(_) => return None,
    };
    Some((action, lease_id))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use serde_json::{Value, json};

    use crate::config::Settings;
    use crate::routes::{Answer, Incoming};
    use crate::turn::App;
    use crate::visibility::Viewer;

    fn sealed_place(config_json: &str) -> (Arc<App>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("orb-f18-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), config_json).unwrap();
        let env = HashMap::from([
            ("TZ".to_owned(), "UTC".to_owned()),
            ("OMB_TEST_SEALED_PATH".to_owned(), "1".to_owned()),
            ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
            ("HOME".to_owned(), dir.to_string_lossy().into_owned()),
        ]);
        let app = App::open(Settings::load(&dir, &env).unwrap()).unwrap();
        (app, dir)
    }

    struct ReqOpts<'a> {
        content_type: Option<&'a str>,
        is_paired: bool,
        is_same_origin: bool,
        authorization: Option<&'a str>,
    }

    impl Default for ReqOpts<'_> {
        fn default() -> Self {
            Self {
                content_type: None,
                is_paired: false,
                is_same_origin: true,
                authorization: None,
            }
        }
    }

    async fn req_full(
        app: &Arc<App>,
        method: &str,
        raw_path: &str,
        body: &str,
        opts: ReqOpts<'_>,
    ) -> (u16, Vec<(String, String)>, Value) {
        let (path, query) = raw_path.split_once('?').unwrap_or((raw_path, ""));
        let incoming = Incoming {
            method,
            path,
            query,
            last_event_id: None,
            viewer: Viewer::All,
            is_admin: true,
            is_paired_session: opts.is_paired,
            companion: false,
            actor_key: None,
            sender: None,
            session_id: None,
            session_live: None,
            authorization: opts.authorization.map(str::to_owned),
            content_type: opts.content_type.map(str::to_owned),
            content_length: None,
            range: None,
            computer_secret: None,
            if_none_match: None,
            companion_device: None,
            has_origin: !opts.is_same_origin,
            is_same_origin: opts.is_same_origin,
            is_service: false,
            companion_device_header: None,
            body: body.as_bytes(),
            body_too_large: false,
        };
        match app.handle(incoming).await {
            Answer::Json(status, text) => {
                (status, Vec::new(), serde_json::from_str(&text).unwrap())
            }
            Answer::Bytes {
                status,
                headers,
                body,
            } => (status, headers, serde_json::from_slice(&body).unwrap()),
            Answer::NotPorted(reason) => (501, Vec::new(), json!({ "notPorted": reason })),
            Answer::Empty(status, _) => (status, Vec::new(), Value::Null),
            Answer::Events(_) => (200, Vec::new(), json!("events")),
            Answer::Pass => (0, Vec::new(), Value::Null),
        }
    }

    async fn req_json(app: &Arc<App>, method: &str, path: &str, body: &str) -> (u16, Value) {
        let content_type = (method != "GET").then_some("application/json");
        let (status, _, val) = req_full(
            app,
            method,
            path,
            body,
            ReqOpts {
                content_type,
                ..Default::default()
            },
        )
        .await;
        (status, val)
    }

    #[tokio::test]
    async fn base_inventory_and_local_computer_endpoints_match_original() {
        let (app, dir) = sealed_place(
            r#"{"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/nowhere/claude"}}}}"#,
        );

        let (status, headers, boxes) =
            req_full(&app, "GET", "/api/computers/boxes", "", ReqOpts::default()).await;
        assert_eq!(status, 200);
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "cache-control" && v == "private, no-store")
        );
        assert_eq!(
            boxes,
            json!({"configured":false,"available":false,"problem":null,"instances":[]})
        );

        let (status, headers, frames) =
            req_full(&app, "GET", "/api/computers/frames", "", ReqOpts::default()).await;
        assert_eq!(status, 200);
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "cache-control" && v == "private, no-store")
        );
        assert_eq!(frames["configured"], json!(false));
        assert_eq!(frames["available"], json!(false));
        assert!(frames["now"].as_i64().is_some());
        assert_eq!(frames["computers"], json!([]));

        let (status, vps) = req_json(&app, "GET", "/api/computers/vps", "").await;
        assert_eq!(status, 200);
        assert_eq!(
            vps,
            json!({"configured":false,"available":false,"vpsAliases":[],"problem":null,"instances":[]})
        );

        let (status, local) = req_json(&app, "GET", "/api/local-computer", "").await;
        assert_eq!(status, 200);
        assert_eq!(local["runtime"], Value::Null);
        assert_eq!(
            local["problem"],
            json!("Install a supported container runtime first")
        );
        assert_eq!(local["target_key"], json!("shared"));
        assert_eq!(local["viewer_port"], json!(6080));
        assert_eq!(local["viewer_url"], json!("http://127.0.0.1:6080/vnc.html"));
        assert_eq!(local["idle_timeout_ms"], json!(28_800_000));
        assert_eq!(local["mode"], json!("shared"));
        assert_eq!(local["max_instances"], json!(2));

        // Paired session rewrites viewer_url to desktop-viewer proxy path.
        let (status, _, paired_local) = req_full(
            &app,
            "GET",
            "/api/local-computer",
            "",
            ReqOpts {
                is_paired: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(
            paired_local["viewer_url"],
            json!("/desktop-viewer#target=local%2Fshared")
        );

        let (status, instances) = req_json(&app, "GET", "/api/local-computer/instances", "").await;
        assert_eq!(status, 200);
        assert_eq!(
            instances,
            json!({"instances":[],"maxInstances":2,"available":false,"problem":"Install a supported container runtime first"})
        );

        let (status, stop_resp) = req_json(&app, "POST", "/api/local-computer/stop", "{}").await;
        assert_eq!(status, 409);
        assert_eq!(
            stop_resp,
            json!({"error":"Install a supported container runtime first"})
        );

        let (status, headers, shot_resp) = req_full(
            &app,
            "POST",
            "/api/local-computer/screenshot",
            "{}",
            ReqOpts {
                content_type: Some("application/json"),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(status, 409);
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "cache-control" && v == "private, no-store")
        );
        assert_eq!(
            shot_resp,
            json!({"error":"Install a supported container runtime first"})
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bot_computer_control_take_lease_check_release_and_recovery_work() {
        let (app, dir) = sealed_place(
            r#"{"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/nowhere/claude"}}}}"#,
        );
        let (status, created) = req_json(&app, "POST", "/api/bots", r#"{"name":"Worker"}"#).await;
        assert_eq!(status, 201);
        let bot_id = created["bot"]["id"].as_str().unwrap().to_owned();

        let (status, comp) =
            req_json(&app, "GET", &format!("/api/bots/{bot_id}/computer"), "").await;
        assert_eq!(status, 200);
        assert_eq!(
            comp,
            json!({"surface":"cloud","backend":"box","configured":false,"box":null})
        );

        let (status, ctrl0) = req_json(
            &app,
            "GET",
            &format!("/api/bots/{bot_id}/computer/control"),
            "",
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(
            ctrl0,
            json!({"held":false,"helpReason":null,"heldSinceMs":null})
        );

        let lease = "lease_1234567890abcdef";
        let (status, taken) = req_json(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/computer/control"),
            &format!(r#"{{"action":"take","controlLeaseId":"{lease}"}}"#),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(taken["held"], json!(true));
        assert_eq!(taken["owned"], json!(true));
        assert_eq!(taken["acquired"], json!(true));

        let (status, checked) = req_json(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/computer/control"),
            &format!(r#"{{"action":"check","controlLeaseId":"{lease}"}}"#),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(checked["owned"], json!(true));

        let (status, released) = req_json(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/computer/control"),
            &format!(r#"{{"action":"release","controlLeaseId":"{lease}"}}"#),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(released["held"], json!(false));
        assert_eq!(released["released"], json!(true));

        // Phone (bearer session) taking shared Local VM without lease is refused with 400.
        let (status, _, phone_refusal) = req_full(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/computer/control"),
            r#"{"action":"take"}"#,
            ReqOpts {
                content_type: Some("application/json"),
                is_paired: true,
                authorization: Some("Bearer omb_sess_testtoken"),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(status, 400);
        assert!(
            phone_refusal["error"]
                .as_str()
                .unwrap()
                .contains("controlLeaseId")
        );

        // Recovery GET & POST validation
        let (status, headers, rec) = req_full(
            &app,
            "GET",
            &format!("/api/bots/{bot_id}/computer/recovery"),
            "",
            ReqOpts::default(),
        )
        .await;
        assert_eq!(status, 200);
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "cache-control" && v == "private, no-store")
        );
        assert_eq!(rec, json!({"recovery":null,"answering":null,"disk":null}));

        let (status, bad_rec) = req_json(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/computer/recovery"),
            r#"{"action":"nope"}"#,
        )
        .await;
        assert_eq!(status, 400);
        assert_eq!(
            bad_rec,
            json!({"error":"action must be restart or replace"})
        );

        let (status, vc) = req_json(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/computer/viewer-close"),
            "{}",
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(vc, json!({"closed":false}));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn desktop_viewer_enforces_same_origin_query_validation_and_unavailable_409() {
        let (app, dir) = sealed_place(
            r#"{"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/nowhere/claude"}}}}"#,
        );

        let (status, headers, body) = req_full(
            &app,
            "GET",
            "/api/desktop-viewer/local/shared",
            "",
            ReqOpts::default(),
        )
        .await;
        assert_eq!(status, 409);
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "cache-control" && v == "private, no-store")
        );
        assert_eq!(
            body,
            json!({"error":"The desktop is not available. Open it again from OpenMausBot."})
        );

        // Cross-origin refused with 403
        let (status, _, body) = req_full(
            &app,
            "GET",
            "/api/desktop-viewer/local/shared",
            "",
            ReqOpts {
                is_same_origin: false,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(status, 403);
        assert_eq!(body, json!({"error":"forbidden"}));

        // Non-GET refused with 405
        let (status, _, body) = req_full(
            &app,
            "POST",
            "/api/desktop-viewer/local/shared",
            "{}",
            ReqOpts {
                content_type: Some("application/json"),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(status, 405);
        assert_eq!(body, json!({"error":"method not allowed"}));

        // Missing paired controlLeaseId
        let (status, body) = req_json(
            &app,
            "GET",
            "/api/desktop-viewer/local/shared?botId=abc",
            "",
        )
        .await;
        assert_eq!(status, 400);
        assert_eq!(
            body,
            json!({"error":"botId and controlLeaseId go together"})
        );

        // Unknown pool seat -> 404 Desktop not found
        let (status, body) = req_json(&app, "GET", "/api/desktop-viewer/local/pool-99", "").await;
        assert_eq!(status, 404);
        assert_eq!(body, json!({"error":"Desktop not found"}));

        // Invalid path -> 404 no route
        let (status, body) = req_json(&app, "GET", "/api/desktop-viewer/local/bad", "").await;
        assert_eq!(status, 404);
        assert_eq!(
            body,
            json!({"error":"no route: GET /api/desktop-viewer/local/bad"})
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn box_vps_and_host_runtime_501_boundaries_fire_cleanly() {
        // Fake docker executable on PATH -> 501 without executing it.
        let dir = std::env::temp_dir().join(format!("orb-f18-501-{}", uuid::Uuid::new_v4()));
        let bin = dir.join("fake-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_docker = bin.join("docker");
        std::fs::write(&fake_docker, "#!/bin/sh\nexit 99\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(
            dir.join("config.json"),
            r#"{"box":{"token":"boat_fake"},"vps":{"sshAlias":"myvps"},"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/nowhere/claude"}}}}"#,
        )
        .unwrap();
        let env = HashMap::from([
            ("TZ".to_owned(), "UTC".to_owned()),
            ("OMB_TEST_SEALED_PATH".to_owned(), "1".to_owned()),
            ("PATH".to_owned(), bin.to_string_lossy().into_owned()),
            ("HOME".to_owned(), dir.to_string_lossy().into_owned()),
        ]);
        let app = App::open(Settings::load(&dir, &env).unwrap()).unwrap();

        let (status, _) = req_json(&app, "GET", "/api/local-computer", "").await;
        assert_eq!(status, 501);
        let (status, _) = req_json(&app, "GET", "/api/computers/boxes", "").await;
        assert_eq!(status, 501);
        let (status, _) = req_json(&app, "GET", "/api/computers/frames", "").await;
        assert_eq!(status, 501);
        let (status, _) = req_json(&app, "GET", "/api/computers/vps", "").await;
        assert_eq!(status, 501);
        let (status, _) = req_json(&app, "GET", "/api/team-computers", "").await;
        assert_eq!(status, 501);

        // POST /api/team-computers with Boat configured returns 501 BEFORE creating a registry file.
        let (status, _) = req_json(
            &app,
            "POST",
            "/api/team-computers",
            r#"{"name":"Design","requestId":"44444444-4444-4444-8444-444444444444","acknowledgeCost":true}"#,
        )
        .await;
        assert_eq!(status, 501);
        assert!(!dir.join("team-computers.json").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn desktop_shared_computer_control_when_desktop_managed() {
        let dir = std::env::temp_dir().join(format!("orb-f18-desk-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.json"),
            r#"{"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/nowhere/claude"}}}}"#,
        )
        .unwrap();
        let env = HashMap::from([
            ("TZ".to_owned(), "UTC".to_owned()),
            ("OMB_TEST_SEALED_PATH".to_owned(), "1".to_owned()),
            ("OMB_DESKTOP_PARENT".to_owned(), "1".to_owned()),
            ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
            ("HOME".to_owned(), dir.to_string_lossy().into_owned()),
        ]);
        let app = App::open(Settings::load(&dir, &env).unwrap()).unwrap();

        // Paired session rejected with 403
        let (status, _, body) = req_full(
            &app,
            "POST",
            "/api/desktop/shared-computer-control",
            r#"{"id":"11111111-1111-4111-8111-111111111111","action":"acquire"}"#,
            ReqOpts {
                content_type: Some("application/json"),
                is_paired: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(status, 403);
        assert_eq!(body, json!({"error":"Local desktop only"}));

        // Invalid lease payload -> 400
        let (status, body) = req_json(
            &app,
            "POST",
            "/api/desktop/shared-computer-control",
            r#"{"id":"not-a-uuid","action":"acquire"}"#,
        )
        .await;
        assert_eq!(status, 400);
        assert_eq!(body, json!({"error":"Invalid computer lease"}));

        // Acquire / renew / release succeed on loopback
        for action in ["acquire", "renew", "release"] {
            let (status, body) = req_json(
                &app,
                "POST",
                "/api/desktop/shared-computer-control",
                &format!(r#"{{"id":"11111111-1111-4111-8111-111111111111","action":"{action}"}}"#),
            )
            .await;
            assert_eq!(status, 200);
            assert_eq!(body, json!({"ok":true}));
        }

        // Body over 1024 bytes -> 413
        let big = format!(
            r#"{{"id":"11111111-1111-4111-8111-111111111111","action":"acquire","pad":"{}"}}"#,
            "a".repeat(1100)
        );
        let (status, body) =
            req_json(&app, "POST", "/api/desktop/shared-computer-control", &big).await;
        assert_eq!(status, 413);
        assert_eq!(body, json!({"error":"body too large"}));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn local_vm_per_bot_and_pool_modes_and_boat_deletion_journal_work() {
        let (app, dir) = sealed_place(
            r#"{"localVm":{"mode":"per-bot","maxInstances":4},"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/nowhere/claude"}}}}"#,
        );
        let (_, created) = req_json(&app, "POST", "/api/bots", r#"{"name":"Solo"}"#).await;
        let bot_id = created["bot"]["id"].as_str().unwrap().to_owned();

        let (status, body) = req_json(&app, "POST", "/api/local-computer/run", "{}").await;
        assert_eq!(status, 409);
        assert_eq!(
            body,
            json!({"error":"Per-bot mode creates each desktop from that bot's Computer panel"})
        );

        let (status, bot_vm) = req_json(
            &app,
            "GET",
            &format!("/api/bots/{bot_id}/local-computer"),
            "",
        )
        .await;
        assert_eq!(status, 200);
        assert!(bot_vm["target_key"].as_str().unwrap().starts_with("bot:"));
        assert_eq!(bot_vm["viewer_port"], Value::Null);
        assert_eq!(bot_vm["viewer_url"], json!(""));

        let (status, body) = req_json(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/local-computer/run"),
            "{}",
        )
        .await;
        assert_eq!(status, 409);
        assert_eq!(
            body,
            json!({"error":"Install a supported container runtime first"})
        );

        // Boat deletion journal fence
        std::fs::write(
            dir.join("box-delete-requests.json"),
            r#"{"version":1,"records":[{"boxId":"bx_23456789","name":"ogb-a-123456","ownerBotId":null,"phase":"prepared","requestedAt":1790000000000,"updatedAt":1790000000000}]}"#,
        )
        .unwrap();
        let (status, body) =
            req_json(&app, "POST", "/api/computers/boxes/bx_23456789/sleep", "{}").await;
        assert_eq!(status, 409);
        assert!(body["error"].as_str().unwrap().contains("being deleted"));
        let (status, _) = req_json(
            &app,
            "POST",
            "/api/computers/boxes/bx_23456789/delete",
            r#"{"confirmName":"ogb-a-123456"}"#,
        )
        .await;
        assert_eq!(status, 501);

        let _ = std::fs::remove_dir_all(&dir);

        // Pool mode
        let (pool_app, pool_dir) = sealed_place(
            r#"{"localVm":{"mode":"pool","maxInstances":2},"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/nowhere/claude"}}}}"#,
        );
        let (_, created) = req_json(&pool_app, "POST", "/api/bots", r#"{"name":"Pooler"}"#).await;
        let pool_bot = created["bot"]["id"].as_str().unwrap().to_owned();

        let (status, body) = req_json(&pool_app, "POST", "/api/local-computer/run", "{}").await;
        assert_eq!(status, 409);
        assert_eq!(
            body,
            json!({"error":"Pool mode creates its desktops automatically from conversation turns"})
        );

        let (status, pool_vm) = req_json(
            &pool_app,
            "GET",
            &format!("/api/bots/{pool_bot}/local-computer"),
            "",
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(pool_vm["target_key"], json!("pool:0"));

        let (status, body) = req_json(
            &pool_app,
            "POST",
            &format!("/api/bots/{pool_bot}/local-computer/join"),
            "{}",
        )
        .await;
        assert_eq!(status, 409);
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("Phone control is not available in pool mode")
        );

        let _ = std::fs::remove_dir_all(&pool_dir);
    }
}
