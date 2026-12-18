//! Companion route gate (`companion/src/routes.ts`): `denyReason` and `isCompanionNotice`.
//!
//! Default deny: a route the harness adds later stays closed to phones until listed here.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

/// `Denial` of `companion/src/routes.ts`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompanionDenial {
    pub status: u16,
    pub error: String,
}

impl CompanionDenial {
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("status".to_owned(), Value::from(self.status));
        out.insert("error".to_owned(), Value::from(self.error.clone()));
        Value::Object(out)
    }
}

struct CompanionRoute {
    method: &'static str,
    path: Regex,
}

struct ExplainedFamily {
    path: Regex,
    error: &'static str,
}

fn ascii_regex(pattern: &str) -> Regex {
    Regex::new(&format!("(?-u){pattern}")).expect("static companion route regex must compile")
}

fn ascii_case_insensitive_regex(pattern: &str) -> Regex {
    Regex::new(&format!("(?i-u){pattern}")).expect("static companion route regex must compile")
}

/// Every request the companion iOS/Android app makes, and nothing else (`ALLOWED`).
///
/// Note on `/api/instances/(?!\.+/)[\w.-]+/claude-update`: JavaScript's negative lookahead rejects
/// a segment consisting solely of dots (`.`, `..`, `...`, ...). Since `[\w.-]+` cannot contain `/`,
/// excluding all-dot segments is equivalent to requiring at least one `[\w-]` character:
/// `[\w.-]*[\w-][\w.-]*`.
static ALLOWED: LazyLock<Vec<CompanionRoute>> = LazyLock::new(|| {
    let entries: &[(&str, &str, bool)] = &[
        ("GET", r"^/api/config$", false),
        ("GET", r"^/api/events$", false),
        ("GET", r"^/api/instances$", false),
        (
            "POST",
            r"^/api/instances/[\w.-]*[\w-][\w.-]*/claude-update$",
            false,
        ),
        ("GET", r"^/api/team-map$", false),
        ("GET", r"^/api/companion/endpoints$", false),
        ("GET", r"^/api/bots$", false),
        ("POST", r"^/api/bots$", false),
        ("PATCH", r"^/api/bots/[\w-]+$", false),
        ("DELETE", r"^/api/bots/[\w-]+$", false),
        ("PUT", r"^/api/bots/order$", false),
        ("POST", r"^/api/sidebar-sections$", false),
        ("POST", r"^/api/bots/[\w-]+/messages$", false),
        ("PATCH", r"^/api/bots/[\w-]+/cards/[\w-]+$", false),
        ("POST", r"^/api/bots/[\w-]+/respond$", false),
        ("POST", r"^/api/bots/[\w-]+/interrupt$", false),
        ("DELETE", r"^/api/bots/[\w-]+/queue/[\w-]+$", false),
        ("POST", r"^/api/bots/[\w-]+/queue/[\w-]+/steer$", false),
        ("POST", r"^/api/bots/[\w-]+/read$", false),
        ("POST", r"^/api/bots/[\w-]+/always-allow$", false),
        ("POST", r"^/api/bots/[\w-]+/messages/[\w-]+/edit$", false),
        (
            "POST",
            r"^/api/bots/[\w-]+/secret-cards/[\w-]+/provide$",
            false,
        ),
        (
            "POST",
            r"^/api/bots/[\w-]+/secret-cards/[\w-]+/save$",
            false,
        ),
        ("POST", r"^/api/bots/[\w-]+/active-branch$", false),
        ("POST", r"^/api/bots/[\w-]+/compact$", false),
        ("POST", r"^/api/bots/[\w-]+/setup-request$", false),
        ("DELETE", r"^/api/bots/[\w-]+/setup-request$", false),
        ("POST", r"^/api/bots/[\w-]+/tasks$", false),
        ("POST", r"^/api/bots/[\w-]+/tasks/[\w-]+$", false),
        ("PATCH", r"^/api/bots/[\w-]+/tasks/[\w-]+$", false),
        ("DELETE", r"^/api/bots/[\w-]+/tasks/[\w-]+$", false),
        ("GET", r"^/api/bots/[\w-]+/overview$", false),
        ("GET", r"^/api/bots/[\w-]+/activity$", false),
        ("GET", r"^/api/bots/[\w-]+/mcp-servers$", false),
        ("GET", r"^/api/bots/[\w-]+/skills$", false),
        ("GET", r"^/api/bots/[\w-]+/data$", false),
        ("POST", r"^/api/bots/[\w-]+/data/page$", false),
        ("GET", r"^/api/bots/[\w-]+/data/cards/c_\d+/image$", false),
        ("GET", r"^/api/team-memory$", false),
        ("POST", r"^/api/team-memory$", false),
        ("PATCH", r"^/api/team-memory/[\w-]+$", false),
        ("DELETE", r"^/api/team-memory/[\w-]+$", false),
        ("PATCH", r"^/api/bots/[\w-]+/profile$", false),
        ("PATCH", r"^/api/bots/[\w-]+/model$", false),
        ("POST", r"^/api/bots/[\w-]+/avatar/generate$", false),
        // CLOUD_DESKTOP_JOIN_ROUTE
        ("POST", r"^/api/bots/[\w-]+/computer/join$", false),
        // CLOUD_DESKTOP_CONTROL_ROUTE
        (
            "POST",
            r"^/api/bots/[\w-]+/computer/(?:control|screenshot|viewer-close)$",
            false,
        ),
        // BROWSER_LIVE_ROUTE
        ("GET", r"^/api/bots/[\w-]+/browser/live$", false),
        // BROWSER_ACTION_ROUTE
        ("POST", r"^/api/bots/[\w-]+/browser/action$", false),
        // LOCAL_VM_SCREENSHOT_ROUTE
        (
            "POST",
            r"^/api/bots/[\w-]+/local-computer/screenshot$",
            false,
        ),
        // LOCAL_VM_JOIN_ROUTE
        ("POST", r"^/api/bots/[\w-]+/local-computer/join$", false),
        ("POST", r"^/api/groups$", false),
        ("POST", r"^/api/groups/[\w-]+/messages$", false),
        ("POST", r"^/api/groups/[\w-]+/interrupt$", false),
        ("DELETE", r"^/api/groups/[\w-]+/queue/[\w-]+$", false),
        ("POST", r"^/api/groups/[\w-]+/queue/[\w-]+/steer$", false),
        ("POST", r"^/api/groups/[\w-]+/read$", false),
        ("POST", r"^/api/groups/[\w-]+/tasks$", false),
        ("POST", r"^/api/groups/[\w-]+/tasks/[\w-]+$", false),
        ("PATCH", r"^/api/groups/[\w-]+/tasks/[\w-]+$", false),
        ("DELETE", r"^/api/groups/[\w-]+/tasks/[\w-]+$", false),
        ("GET", r"^/api/threads/[\w-]+/messages$", false),
        ("GET", r"^/api/threads/[\w-]+/messages/[\w-]+/image$", false),
        ("GET", r"^/api/threads/[\w-]+/messages/[\w-]+/tool$", false),
        (
            "GET",
            r"^/api/threads/[\w-]+/messages/[\w-]+/app(?:/download)?$",
            false,
        ),
        ("POST", r"^/api/bots/[\w-]+/apps/[\w-]+/rpc$", false),
        ("POST", r"^/api/bots/[\w-]+/apps/[\w-]+/context$", false),
        // MESSAGE_FILE_ROUTE
        ("POST", r"^/api/threads/[\w-]+/messages/[\w-]+/file$", false),
        (
            "POST",
            r"^/api/threads/[\w-]+/messages/[\w-]+/reactions$",
            false,
        ),
        ("GET", r"^/api/threads/[\w-]+/export$", false),
        ("POST", r"^/api/threads/[\w-]+/respond$", false),
        ("GET", r"^/api/search$", false),
        ("POST", r"^/api/attachments$", false),
        (
            "GET",
            r"^/api/attachments/[\w-]+\.(?:png|jpe?g|gif|webp|mp3|wav)$",
            true,
        ),
        (
            "DELETE",
            r"^/api/attachments/[\w-]+\.[A-Za-z0-9]{1,10}$",
            false,
        ),
        ("POST", r"^/api/files$", false),
        ("GET", r"^/api/tts/voices$", false),
        ("POST", r"^/api/tts/prepare$", false),
        ("POST", r"^/api/tts/speak$", false),
        ("POST", r"^/api/live/session$", false),
        ("POST", r"^/api/live/call/end$", false),
        ("GET", r"^/api/live/call$", false),
        ("PATCH", r"^/api/live/settings$", false),
        ("PUT", r"^/api/phones/self$", false),
        ("GET", r"^/api/phones/self$", false),
        ("DELETE", r"^/api/phones/self$", false),
        ("GET", r"^/api/phones/self/jobs$", false),
        (
            "POST",
            r"^/api/phones/self/jobs/[\w-]+/(?:lease|result)$",
            false,
        ),
        ("PUT", r"^/api/push/device$", false),
        ("GET", r"^/api/push/device$", false),
        ("DELETE", r"^/api/push/device$", false),
        ("PUT", r"^/api/push/activity$", false),
        ("GET", r"^/api/push/activity$", false),
        ("DELETE", r"^/api/push/activity$", false),
        ("POST", r"^/api/presence/active$", false),
        ("GET", r"^/api/routines$", false),
        ("POST", r"^/api/routines$", false),
        ("PATCH", r"^/api/routines/[\w-]+$", false),
        ("DELETE", r"^/api/routines/[\w-]+$", false),
        ("POST", r"^/api/routines/[\w-]+/run$", false),
        ("POST", r"^/api/routine-runs/[\w-]+/(?:cancel|seen)$", false),
        ("POST", r"^/api/limit-resets/continue$", false),
        ("GET", r"^/api/connectors/catalog$", false),
        ("GET", r"^/api/connectors/connected$", false),
        ("GET", r"^/api/connectors$", false),
        ("POST", r"^/api/connectors/[\w-]+/authorize$", false),
        ("DELETE", r"^/api/connectors/[\w-]+/accounts/[\w-]+$", false),
        (
            "GET",
            r"^/api/bots/[\w-]+/connector-cards/[\w-]+/status$",
            false,
        ),
        (
            "POST",
            r"^/api/bots/[\w-]+/connector-cards/[\w-]+/(?:authorize|resume|dismiss)$",
            false,
        ),
        (
            "POST",
            r"^/api/bots/[\w-]+/secret-cards/[\w-]+/(?:resume|dismiss)$",
            false,
        ),
        (
            "POST",
            r"^/api/bots/[\w-]+/sign-in-cards/[\w-]+/(?:done|cancel)$",
            false,
        ),
    ];
    entries
        .iter()
        .map(|&(method, pattern, ci)| CompanionRoute {
            method,
            path: if ci {
                ascii_case_insensitive_regex(pattern)
            } else {
                ascii_regex(pattern)
            },
        })
        .collect()
});

static COMPANION_NOTICES: LazyLock<Vec<CompanionRoute>> = LazyLock::new(|| {
    vec![CompanionRoute {
        method: "POST",
        path: ascii_regex(r"^/api/live/device-revoked$"),
    }]
});

static EXPLAINED: LazyLock<Vec<ExplainedFamily>> = LazyLock::new(|| {
    let entries: &[(&str, &str)] = &[
        (
            r"^/api/(companion|devices)(/|$)",
            "Remote access settings are managed on the host computer",
        ),
        (
            r"^/api/config$",
            "API keys can only be changed on your computer",
        ),
        (
            r"^/api/local-computer(/|$)",
            "the Local VM is set up on your computer",
        ),
        (
            r"^/api/webhooks(/|$)",
            "webhooks are set up on your computer",
        ),
        (
            r"^/api/connectors(/|$)",
            "connected apps are set up on your computer",
        ),
        (
            r"^/api/routines(/|$)",
            "this routine operation is only available on your computer",
        ),
        (
            r"^/api/teams(/|$)",
            "teams are imported and exported on your computer",
        ),
    ];
    entries
        .iter()
        .map(|&(pattern, error)| ExplainedFamily {
            path: ascii_regex(pattern),
            error,
        })
        .collect()
});

/// `isCompanionNotice(method, path)` of `companion/src/routes.ts`.
pub fn is_companion_notice(method: &str, path: &str) -> bool {
    COMPANION_NOTICES
        .iter()
        .any(|route| route.method == method && route.path.is_match(path))
}

/// `denyReason({ path, method, authenticated })` of `companion/src/routes.ts`.
pub fn deny_reason(method: &str, path: &str, authenticated: bool) -> Option<CompanionDenial> {
    if method == "POST" && path == "/api/pair" {
        return None;
    }
    if method == "GET" && path == "/api/health" {
        return None;
    }
    if !authenticated {
        return Some(CompanionDenial {
            status: 401,
            error: "pair this device from Remote access settings on the host computer".to_owned(),
        });
    }
    if ALLOWED
        .iter()
        .any(|route| route.method == method && route.path.is_match(path))
    {
        return None;
    }
    if let Some(explained) = EXPLAINED.iter().find(|family| family.path.is_match(path)) {
        return Some(CompanionDenial {
            status: 403,
            error: explained.error.to_owned(),
        });
    }
    Some(CompanionDenial {
        status: 404,
        error: format!("no route: {method} {path}"),
    })
}
