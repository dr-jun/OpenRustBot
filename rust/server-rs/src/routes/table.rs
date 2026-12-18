//! Single declarative route table shared by the front door (`rust/app`) and `App::handle`.
//!
//! Adding a new route bundle requires two steps:
//! 1. Add a domain module under `rust/server-rs/src/routes/` exporting `pub(super) const ROUTES: &[RouteSpec]`.
//! 2. Add one line for it in [`ROUTE_GROUPS`] below (and `mod <domain>;` in `routes/mod.rs`).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::turn::App;

use super::{
    Answer, Incoming, app_settings, app_triggers, bot_api, bot_data, bot_link, bot_memory,
    bot_messages, bot_moves, bot_settings, bot_skills, bots, browser, calendar_calls, cards,
    chat_actions, check_backs, computers, connectors_email, files_threads, groups, holds,
    inbox_today, instances, internal, is_file_name, is_id, is_slug, jobs, live, mcp_servers,
    media_apps, move_freeze, notifications, observability, people, phones, places_elsewhere,
    published_apps, routines, setup_routes, share_library, shared_computers, sidebar_sections,
    tasks, team_context, themes, tts, undo, usage, vault_logins, web_panels, webhooks,
    workspace_backup,
};

/// One segment of an `/api/...` route pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seg {
    /// Exact literal segment (e.g. `"bots"`, `"tasks"`, `"delete"`).
    Lit(&'static str),
    /// Identifier segment (`[\w-]+` at dispatch; non-empty at front-door classification).
    Id,
    /// Lowercase skill slug segment (`[a-z0-9-]+` at dispatch; non-empty at front-door classification).
    Slug,
    /// Attachment file name segment (`[\w.-]+` at dispatch; non-empty at front-door classification).
    FileName,
    /// Any segment of 1 to this many bytes (`[^/]{1,N}` of a raw path).
    Any(usize),
}

/// URL pathname shape matched by one [`RouteSpec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutePattern {
    /// Exact segments following the leading `"/api/"`.
    Exact(&'static [Seg]),
    /// Prefix match on the full normalized pathname (e.g. `"/api/internal/"`).
    Prefix(&'static str),
}

pub type SyncRouteFn = fn(&App, Incoming<'_>, &[&str]) -> Answer;
pub type AsyncRouteFn = for<'a> fn(
    &'a Arc<App>,
    Incoming<'a>,
    &'a [&'a str],
) -> Pin<Box<dyn Future<Output = Answer> + Send + 'a>>;

#[derive(Clone, Copy)]
pub enum RouteHandler {
    Sync(SyncRouteFn),
    Async(AsyncRouteFn),
}

/// One row of the single route table.
#[derive(Clone, Copy)]
pub struct RouteSpec {
    /// Human-readable route label (e.g. `"GET /api/bots/{id}"`). Must be unique.
    pub label: &'static str,
    /// Exact HTTP method, or `None` to match any method (used for `"/api/internal/*"`).
    pub method: Option<&'static str>,
    pub pattern: RoutePattern,
    /// Whether paired personal-server sessions may enter this route after the auth gate.
    pub paired_allowed: bool,
    pub handler: RouteHandler,
}

/// Single authoritative list of all server route bundles, in exact precedence order.
/// `internal::ROUTES` must stay first so `/api/internal/*` never reaches the fallback original.
pub const ROUTE_GROUPS: &[&[RouteSpec]] = &[
    internal::ROUTES,
    move_freeze::ROUTES,
    bot_settings::ROUTES,
    bots::ROUTES,
    tasks::ROUTES,
    bot_messages::ROUTES,
    chat_actions::ROUTES,
    bot_memory::ROUTES,
    bot_skills::ROUTES,
    notifications::ROUTES,
    files_threads::ROUTES,
    themes::ROUTES,
    sidebar_sections::ROUTES,
    team_context::ROUTES,
    webhooks::ROUTES,
    app_triggers::ROUTES,
    check_backs::ROUTES,
    calendar_calls::ROUTES,
    tts::ROUTES,
    live::ROUTES,
    app_settings::ROUTES,
    usage::ROUTES,
    mcp_servers::ROUTES,
    groups::ROUTES,
    inbox_today::ROUTES,
    cards::ROUTES,
    holds::ROUTES,
    undo::ROUTES,
    jobs::ROUTES,
    web_panels::ROUTES,
    instances::ROUTES,
    vault_logins::ROUTES,
    people::ROUTES,
    bot_link::ROUTES,
    bot_moves::ROUTES,
    places_elsewhere::ROUTES,
    shared_computers::ROUTES,
    bot_api::ROUTES,
    routines::ROUTES,
    bot_data::ROUTES,
    workspace_backup::ROUTES,
    published_apps::ROUTES,
    phones::ROUTES,
    observability::ROUTES,
    computers::ROUTES,
    browser::ROUTES,
    media_apps::ROUTES,
    connectors_email::ROUTES,
    setup_routes::ROUTES,
    share_library::ROUTES,
];

/// Matches an exact HTTP method and normalized pathname for front-door classification using the
/// same strict dynamic segment character classes (`is_id`, `is_slug`, `is_file_name`) as
/// [`dispatch`].
///
/// Requests with an unmapped HTTP method or malformed dynamic segment on an owned path shape fall
/// through to [`is_owned_path_shape`], which routes them to `404 {"error":"no route: ..."}`
/// without buffering request bodies.
pub fn match_route(method: &str, path: &str) -> Option<&'static RouteSpec> {
    let api_segments: Option<Vec<&str>> = path
        .strip_prefix("/api/")
        .map(|rest| rest.split('/').collect());
    for group in ROUTE_GROUPS {
        for spec in *group {
            if spec.method.is_some_and(|expected| expected != method) {
                continue;
            }
            match spec.pattern {
                RoutePattern::Prefix(prefix) => {
                    if path.starts_with(prefix) {
                        return Some(spec);
                    }
                }
                RoutePattern::Exact(pattern) => {
                    let Some(segments) = api_segments.as_deref() else {
                        continue;
                    };
                    if segments.len() != pattern.len() {
                        continue;
                    }
                    let matched =
                        pattern
                            .iter()
                            .zip(segments.iter())
                            .all(|(seg, part)| match seg {
                                Seg::Lit(lit) => part == lit,
                                Seg::Id => is_id(part),
                                Seg::Slug => is_slug(part),
                                Seg::FileName => is_file_name(part),
                                Seg::Any(max) => !part.is_empty() && part.len() <= *max,
                            });
                    if matched {
                        return Some(spec);
                    }
                }
            }
        }
    }
    None
}

/// Returns `true` when `path` matches the segment shape (ignoring HTTP method and dynamic-segment
/// character restrictions, requiring only non-empty segments) of at least one route in
/// [`ROUTE_GROUPS`] whose methods are all owned by Rust.
pub fn is_owned_path_shape(_method: &str, path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/") else {
        return false;
    };
    let segments: Vec<&str> = rest.split('/').collect();
    for group in ROUTE_GROUPS {
        for spec in *group {
            match spec.pattern {
                RoutePattern::Prefix(prefix) => {
                    if path.starts_with(prefix) {
                        return true;
                    }
                }
                RoutePattern::Exact(pattern) => {
                    if segments.len() != pattern.len() {
                        continue;
                    }
                    let matched =
                        pattern
                            .iter()
                            .zip(segments.iter())
                            .all(|(seg, part)| match seg {
                                Seg::Lit(lit) => part == lit,
                                Seg::Id | Seg::Slug | Seg::FileName | Seg::Any(_) => {
                                    !part.is_empty()
                                }
                            });
                    if matched {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Looks up whether a route label from [`ROUTE_GROUPS`] is open to paired personal-server sessions.
pub fn route_paired_allowed(label: &str) -> bool {
    for group in ROUTE_GROUPS {
        for spec in *group {
            if spec.label == label {
                return spec.paired_allowed;
            }
        }
    }
    false
}

/// Request body byte cap enforced by the front door after authentication for a [`ROUTE_GROUPS`]
/// label (`server/harness/http.ts:38`, `server/routes/threads.ts:386, 445`).
pub fn route_body_limit(label: &str) -> usize {
    match label {
        "/api/internal/*" => crate::mcp_http::MAX_INPUT_BYTES,
        "POST /api/attachments" => crate::attachments::IMAGE_MAX_BYTES,
        "POST /api/files" => crate::attachments::FILE_MAX_BYTES,
        "PUT /api/usage/caps" => super::usage::CAPS_BODY_LIMIT_BYTES,
        "POST /api/limit-resets/release"
        | "POST /api/limit-resets/continue"
        | "POST /api/limit-resets/after-reset" => super::usage::LIMIT_BODY_LIMIT_BYTES,
        "POST /api/move/freeze" | "DELETE /api/move/freeze" => {
            super::move_freeze::MOVE_FREEZE_BODY_LIMIT_BYTES
        }
        "PUT /api/themes/{id}" => super::themes::THEME_SAVE_BODY_LIMIT_BYTES,
        "POST /api/themes/import" => super::themes::THEME_IMPORT_BODY_LIMIT_BYTES,
        "PUT /api/workspace/banner" => crate::workspace_banner::BANNER_MAX_BYTES,
        "PUT /api/me" => super::people::ME_BODY_LIMIT_BYTES,
        "POST /api/presence/active" => super::people::PRESENCE_BODY_LIMIT_BYTES,
        "ANY /api/shared-computers/*" => super::shared_computers::BODY_LIMIT_BYTES,
        "POST /api/workspace-backup/export" | "POST /api/workspace-backup/export-jobs/{id}" => {
            super::workspace_backup::EXPORT_BODY_LIMIT_BYTES
        }
        "POST /api/workspace-backup/upload" => super::workspace_backup::UPLOAD_BUFFER_LIMIT_BYTES,
        "POST /api/keys/test" => super::observability::KEYS_TEST_BODY_LIMIT_BYTES,
        "POST /api/diagnostics/launch" => super::observability::LAUNCH_DIAGNOSTICS_BODY_LIMIT_BYTES,
        "POST /api/desktop/shared-computer-control" => {
            super::computers::SHARED_COMPUTER_CONTROL_BODY_LIMIT_BYTES
        }
        "ANY /api/email/*" => super::connectors_email::EMAIL_BODY_LIMIT_BYTES,
        "POST /api/bots/{id}/setup-request" | "DELETE /api/bots/{id}/setup-request" => {
            super::setup_routes::SETUP_REQUEST_BODY_LIMIT_BYTES
        }
        "ANY /api/setup-import" | "ANY /api/setup-import/grok/history" => {
            super::setup_routes::SETUP_IMPORT_BODY_LIMIT_BYTES
        }
        "POST /api/share/import" => super::share_library::SHARE_IMPORT_BODY_LIMIT_BYTES,
        "POST /api/teams/export" => super::share_library::TEAMS_EXPORT_BODY_LIMIT_BYTES,
        "POST /api/teams/import" => super::share_library::TEAMS_IMPORT_BODY_LIMIT_BYTES,
        _ => super::DEFAULT_BODY_LIMIT_BYTES,
    }
}

/// Dispatches a non-internal `/api/...` request against [`ROUTE_GROUPS`] with strict segment checks.
/// Returns `Some(answer)` when a [`RouteSpec`] matched (even if its handler returned
/// [`Answer::Pass`]), or `None` when no route entry matched the method and path.
pub(super) async fn dispatch<'a>(
    app: &'a Arc<App>,
    request: Incoming<'a>,
    segments: &[&'a str],
) -> Option<Answer> {
    let mut params: Vec<&'a str> = Vec::with_capacity(4);
    for group in ROUTE_GROUPS {
        for spec in *group {
            if spec
                .method
                .is_some_and(|expected| expected != request.method)
            {
                continue;
            }
            match spec.pattern {
                RoutePattern::Prefix(prefix) => {
                    if prefix == "/api/internal/" || !request.path.starts_with(prefix) {
                        continue;
                    }
                    params.clear();
                    return Some(match spec.handler {
                        RouteHandler::Sync(f) => f(app, request, &params),
                        RouteHandler::Async(f) => f(app, request, &params).await,
                    });
                }
                RoutePattern::Exact(pattern) => {
                    if segments.len() != pattern.len() {
                        continue;
                    }
                    params.clear();
                    let mut matched = true;
                    for (seg, part) in pattern.iter().zip(segments.iter()) {
                        match seg {
                            Seg::Lit(lit) => {
                                if part != lit {
                                    matched = false;
                                    break;
                                }
                            }
                            Seg::Id => {
                                if !is_id(part) {
                                    matched = false;
                                    break;
                                }
                                params.push(part);
                            }
                            Seg::Slug => {
                                if !is_slug(part) {
                                    matched = false;
                                    break;
                                }
                                params.push(part);
                            }
                            Seg::FileName => {
                                if !is_file_name(part) {
                                    matched = false;
                                    break;
                                }
                                params.push(part);
                            }
                            Seg::Any(max) => {
                                if part.is_empty() || part.len() > *max {
                                    matched = false;
                                    break;
                                }
                                params.push(part);
                            }
                        }
                    }
                    if matched {
                        return Some(match spec.handler {
                            RouteHandler::Sync(f) => f(app, request, &params),
                            RouteHandler::Async(f) => f(app, request, &params).await,
                        });
                    }
                }
            }
        }
    }
    None
}
