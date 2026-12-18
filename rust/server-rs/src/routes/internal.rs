//! Internal capability HTTP routes (`/api/internal/*`, `server/index.ts:12584, 12743-14348`).

use std::sync::Arc;

use crate::turn::App;

use super::table::{RouteHandler, RoutePattern, RouteSpec};
use super::{
    Answer, BodySlice, failed, is_id, json_answer, param, read_body, read_body_limited, refuse,
};

pub(super) const ROUTES: &[RouteSpec] = &[RouteSpec {
    label: "/api/internal/*",
    method: None,
    pattern: RoutePattern::Prefix("/api/internal/"),
    paired_allowed: true,
    handler: RouteHandler::Async(|app, request, _params| {
        Box::pin(async move {
            app.handle_internal(
                request.method,
                request.path,
                request.query,
                request.authorization.as_deref(),
                request.body_slice(),
            )
        })
    }),
}];

/// `requiredCapabilityKind` (`server/index.ts:12757-12772`).
fn required_internal_capability_kind(path: &str) -> crate::internal_cap::CapabilityKind {
    use crate::internal_cap::CapabilityKind;
    if path == "/api/internal/hook" {
        CapabilityKind::Hooks
    } else if path == "/api/internal/browser/mcp" {
        CapabilityKind::Browser
    } else if path == "/api/internal/data/mcp" {
        CapabilityKind::Data
    } else if path == "/api/internal/email/mcp" {
        CapabilityKind::Email
    } else if path == "/api/internal/device/mcp" {
        CapabilityKind::Device
    } else if path.starts_with("/api/internal/lent/mcp/") {
        CapabilityKind::Lent
    } else if path == "/api/internal/phone/claim" {
        CapabilityKind::Phone
    } else if path.starts_with("/api/internal/connectors/") {
        CapabilityKind::Connectors
    } else if matches!(
        path,
        "/api/internal/computer-control"
            | "/api/internal/computer/mcp"
            | "/api/internal/computer/journal"
    ) {
        CapabilityKind::Computer
    } else {
        CapabilityKind::Agents
    }
}

/// Matches every unported internal route registered in the original server's `/api/internal/`
/// block (`server/index.ts:12803-14347`). Path-first handlers that return `405` on wrong HTTP
/// methods keep their exact original `405` response; valid unported `(method, path)` pairs return
/// `Answer::NotPorted` (`501`); unknown paths/methods return `None` -> `404`.
fn unported_original_internal_route(method: &str, path: &str) -> Option<Answer> {
    // Path-first handlers that answer 405 on wrong HTTP method:
    if path.starts_with("/api/internal/lent/mcp/") {
        return Some(if method == "POST" {
            Answer::NotPorted(format!("POST {path}"))
        } else {
            Answer::Empty(405, Some(("allow", "POST")))
        });
    }
    if matches!(
        path,
        "/api/internal/people/message"
            | "/api/internal/devs/report"
            | "/api/internal/check-backs"
            | "/api/internal/bursts"
    ) {
        return Some(if method == "POST" {
            Answer::NotPorted(format!("POST {path}"))
        } else {
            refuse(405, "method not allowed")
        });
    }
    if path == "/api/internal/cloud-computer/reset" {
        return Some(if method == "POST" {
            Answer::NotPorted(format!("POST {path}"))
        } else {
            refuse(405, "POST only")
        });
    }
    if path == "/api/internal/computer-control" {
        return Some(if method == "GET" {
            Answer::NotPorted(format!("GET {path}"))
        } else {
            refuse(405, "method not allowed")
        });
    }

    // Method+path exact handlers (`server/index.ts:12803-14347`):
    let known = match method {
        "GET" => matches!(
            path,
            "/api/internal/notifications"
                | "/api/internal/engine-limits"
                | "/api/internal/waits"
                | "/api/internal/computer/select"
                | "/api/internal/tool-result"
                | "/api/internal/agents"
                | "/api/internal/threads"
                | "/api/internal/rooms"
                | "/api/internal/triggers"
                | "/api/internal/trigger-events"
                | "/api/internal/team-setup-catalog"
                | "/api/internal/team-library"
                | "/api/internal/models"
                | "/api/internal/session-search"
                | "/api/internal/session-read"
                | "/api/internal/skills"
                | "/api/internal/assignment-status"
                | "/api/internal/room-targets"
                | "/api/internal/mcp-servers"
        ),
        "POST" => {
            matches!(
                path,
                "/api/internal/x/search"
                    | "/api/internal/x/user-posts"
                    | "/api/internal/x/post"
                    | "/api/internal/x/profile"
                    | "/api/internal/research/search"
                    | "/api/internal/research/endpoint"
                    | "/api/internal/research/call"
                    | "/api/internal/helpers/decide"
                    | "/api/internal/helpers/extract"
                    | "/api/internal/what-changed"
                    | "/api/internal/notifications/read"
                    | "/api/internal/apps/publish"
                    | "/api/internal/waits"
                    | "/api/internal/waits/cancel"
                    | "/api/internal/meetings/join"
                    | "/api/internal/meetings/status"
                    | "/api/internal/meetings/chat"
                    | "/api/internal/meetings/leave"
                    | "/api/internal/meetings/notes"
                    | "/api/internal/images/edit"
                    | "/api/internal/images/generate"
                    | "/api/internal/share"
                    | "/api/internal/pages/publish"
                    | "/api/internal/pages/unpublish"
                    | "/api/internal/computer/select"
                    | "/api/internal/tool-result"
                    | "/api/internal/options-card"
                    | "/api/internal/memory"
                    | "/api/internal/memory/log"
                    | "/api/internal/browser/mcp"
                    | "/api/internal/computer/journal"
                    | "/api/internal/connectors/find"
                    | "/api/internal/computer/mcp"
                    | "/api/internal/data/mcp"
                    | "/api/internal/email/mcp"
                    | "/api/internal/device/mcp"
                    | "/api/internal/phone/claim"
                    | "/api/internal/thread-title"
                    | "/api/internal/tool-timing"
                    | "/api/internal/attach-file"
                    | "/api/internal/vm-exec"
                    | "/api/internal/trigger-requests"
                    | "/api/internal/team-memory"
                    | "/api/internal/profile-requests"
                    | "/api/internal/model-requests"
                    | "/api/internal/team-setup-requests"
                    | "/api/internal/bot-deletion-requests"
                    | "/api/internal/skills/stage"
                    | "/api/internal/coordinate-bots"
                    | "/api/internal/post-to-thread"
                    | "/api/internal/retry-thread"
                    | "/api/internal/post-to-room"
                    | "/api/internal/threads"
                    | "/api/internal/create-bot"
                    | "/api/internal/create-room"
                    | "/api/internal/manage-room"
                    | "/api/internal/mcp-servers"
                    | "/api/internal/app-settings"
                    | "/api/internal/request-credential"
                    | "/api/internal/request-sign-in"
                    | "/api/internal/fill-login"
                    | "/api/internal/voice-note"
                    | "/api/internal/connectors/mcp"
                    | "/api/internal/connectors/request"
            ) || path
                .strip_prefix("/api/internal/threads/")
                .and_then(|rest| rest.strip_suffix("/close"))
                .is_some_and(is_id)
        }
        _ => false,
    };
    known.then(|| Answer::NotPorted(format!("{method} {path}")))
}

impl App {
    /// Every request under `/api/internal/` (`server/index.ts:12584` `ownMcpHttpRoutes`, then
    /// `server/index.ts:12743-14348`). Never returns [`Answer::Pass`]: the fallback original holds
    /// a separate capability ledger, so unknown paths/methods return the original's `404`/`405`
    /// and unported original endpoints return `501`.
    pub(super) fn handle_internal(
        self: &Arc<Self>,
        method: &str,
        path: &str,
        query: &str,
        authorization: Option<&str>,
        body: BodySlice<'_>,
    ) -> Answer {
        use crate::internal_cap::{AuthorizedHookCap, TURN_ENDED_REFUSAL, internal_body_refusal};
        use crate::mcp_http::{MAX_INPUT_BYTES, McpHttpResponse, McpServerKind, handle_rpc};

        // 1. `ownMcpHttpRoutes` runs in `ROUTES` (`server/index.ts:12584`, `routes/table.ts:27`,
        //    `routes/own-mcp-http.ts:50-63`) BEFORE the `/api/internal/` capability block.
        if let Some(name) = path.strip_prefix("/api/internal/mcp-http/") {
            let Some(kind) = McpServerKind::parse(name) else {
                return refuse(404, "no such MCP server");
            };
            if method != "POST" {
                return Answer::Empty(405, Some(("allow", "POST")));
            }
            let has_bearer = authorization.is_some_and(|raw| {
                raw.strip_prefix("Bearer ")
                    .is_some_and(|tok| !tok.is_empty() && !tok.chars().any(crate::js::is_ws))
            });
            if !has_bearer {
                return refuse(401, "unauthorized");
            }
            let Some(cap) = self.authorize_live_cap(authorization) else {
                return refuse(401, "unauthorized");
            };
            if self.store().bot(&cap.bot_id).is_none() {
                return refuse(401, "unauthorized");
            }
            if cap.kind != kind.capability_kind() {
                return refuse(403, "this internal capability cannot access that service");
            }
            let parsed = match read_body_limited(body, MAX_INPUT_BYTES) {
                Ok(value) => value,
                Err(answer) => return answer,
            };
            return match handle_rpc(self, kind, &cap, &parsed) {
                McpHttpResponse::Accepted => Answer::Empty(202, None),
                McpHttpResponse::Json(reply) => json_answer(200, reply),
            };
        }

        // 2. Capability lookup: live capability or ended-turn late-tool-result window
        //    (`server/index.ts:12744-12747`).
        let Some(cap) = self.authorize_hook_cap(authorization) else {
            return refuse(401, "unauthorized");
        };
        // 3. Owning bot must still exist (`server/index.ts:12748-12751`).
        if self.store().bot(cap.bot_id()).is_none() {
            return refuse(401, "unauthorized");
        }
        // 4. Required capability kind for the path (`server/index.ts:12757-12775`).
        let required_kind = required_internal_capability_kind(path);
        if cap.kind() != required_kind {
            return refuse(403, "this internal capability cannot access that service");
        }
        // 5. Query-parameter bot/thread ownership checks (`server/index.ts:12778-12787`).
        for key in ["self", "fromBotId", "botId"] {
            if let Some(value) = param(query, key)
                && value != cap.bot_id()
            {
                return refuse(403, "the internal capability belongs to a different bot");
            }
        }
        if let Some(value) = param(query, "fromThreadId")
            && value != cap.thread_id()
        {
            return refuse(
                403,
                "the internal capability belongs to a different conversation",
            );
        }

        // 6. Ported internal route: `POST /api/internal/hook` (`server/index.ts:12846-12850`).
        if method == "POST" && path == "/api/internal/hook" {
            let parsed = match read_body(body) {
                Ok(value) => value,
                Err(answer) => return answer,
            };
            let turn_ended = match &cap {
                AuthorizedHookCap::Live(live) => !self.is_live_cap_active(live),
                AuthorizedHookCap::EndedTurn(_) => true,
            };
            if turn_ended && self.ended_turn_hook_cap(authorization).is_none() {
                return refuse(401, TURN_ENDED_REFUSAL);
            }
            if let Some(err) = internal_body_refusal(&parsed, cap.bot_id(), cap.thread_id()) {
                return refuse(403, err);
            }
            return match crate::hooks::ingest_engine_hook(
                self,
                cap.bot_id(),
                cap.thread_id(),
                &parsed,
                authorization,
                turn_ended,
            ) {
                Ok(result) => json_answer(200, result),
                Err(error) => failed(error),
            };
        }

        // 7. Unported original internal routes (`server/index.ts:12803-14347`):
        //    known routes return `501` (or the original's exact `405` for path-first handlers);
        //    every unknown path or unmatched method falls through to `404` (`:14348`).
        if let Some(answer) = unported_original_internal_route(method, path) {
            return answer;
        }
        refuse(404, "unknown internal endpoint")
    }
}
