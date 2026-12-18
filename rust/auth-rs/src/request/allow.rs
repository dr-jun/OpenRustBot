//! `SERVICE_ALLOW`, `serviceAllowed`, `CLIENT_ALLOW`, and `requiredScope` (`server/request-auth.ts`).
//!
//! Every row of both allowlists is preserved one-to-one without merging or omitting. All regular
//! expressions compile with `(?-u)` so `\w` and `\d` match ASCII only, matching JavaScript RegExp.

use std::sync::LazyLock;

use regex::Regex;

use crate::record::Scope;

/// Feature flags gating optional entries in [`CLIENT_ALLOW`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Feature {
    SharedComputers,
}

impl Feature {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SharedComputers => "sharedComputers",
        }
    }
}

/// `features` passed to [`required_scope`] and [`crate::request::ResolveOptions`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Features {
    pub shared_computers: bool,
}

impl Features {
    pub fn enabled(self, feature: Feature) -> bool {
        match feature {
            Feature::SharedComputers => self.shared_computers,
        }
    }
}

/// One row of [`SERVICE_ALLOW`].
#[derive(Debug)]
pub struct ServiceRule {
    pub methods: &'static [&'static str],
    pub pattern: &'static str,
    pub path: Regex,
}

/// One row of [`CLIENT_ALLOW`].
#[derive(Debug)]
pub struct ClientRule {
    pub methods: &'static [&'static str],
    pub pattern: &'static str,
    pub path: Regex,
    pub feature: Option<Feature>,
}

fn ascii_regex(pattern: &str) -> Regex {
    Regex::new(&format!("(?-u){pattern}")).expect("static allowlist regex must compile")
}

/// What a `service`-trust loopback caller may reach (`SERVICE_ALLOW`, 17 rows).
pub static SERVICE_ALLOW: LazyLock<Vec<ServiceRule>> = LazyLock::new(|| {
    let raw: &[(&[&str], &str)] = &[
        (&["GET"], r"^/api/health$"),
        (&["GET"], r"^/api/health/engines$"),
        (&["GET"], r"^/api/auth/session$"),
        (&["GET"], r"^/api/edition$"),
        (&["GET"], r"^/api/brand$"),
        (&["GET"], r"^/api/seats$"),
        (&["GET"], r"^/api/bots$"),
        (&["GET"], r"^/api/threads/[\w-]+/messages$"),
        (&["GET"], r"^/api/attachments/[\w.-]+$"),
        (&["POST"], r"^/api/bots/[\w-]+/tasks$"),
        (&["POST"], r"^/api/bots/[\w-]+/messages/guarded$"),
        (&["GET"], r"^/api/bots/[\w-]+/requests/[\w-]+$"),
        (&["POST"], r"^/api/bots/[\w-]+/requests/[\w-]+/interrupt$"),
        (&["DELETE"], r"^/api/bots/[\w-]+/queue/[\w-]+$"),
        (&["POST"], r"^/api/threads/[\w-]+/respond$"),
        (
            &["GET", "POST", "PUT", "PATCH", "DELETE"],
            r"^/api/internal/",
        ),
        (&["POST"], r"^/api/testing/internal-capability$"),
    ];
    raw.iter()
        .map(|&(methods, pattern)| ServiceRule {
            methods,
            pattern,
            path: ascii_regex(pattern),
        })
        .collect()
});

/// `serviceAllowed(method, path)`.
pub fn service_allowed(method: &str, path: &str) -> bool {
    let upper = method.to_uppercase();
    SERVICE_ALLOW
        .iter()
        .any(|rule| rule.methods.contains(&upper.as_str()) && rule.path.is_match(path))
}

/// What a `client` session may do (`CLIENT_ALLOW`, 146 rows). Default deny: anything unlisted
/// requires `Scope::Admin`.
pub static CLIENT_ALLOW: LazyLock<Vec<ClientRule>> = LazyLock::new(|| {
    let raw: &[(&[&str], &str, Option<Feature>)] = &[
        (&["GET"], r"^/api/auth/session$", None),
        (&["GET"], r"^/api/notifications$", None),
        (&["POST"], r"^/api/notifications/read-all$", None),
        (&["POST"], r"^/api/notifications/[\w-]+/read$", None),
        (&["GET"], r"^/api/updates/check$", None),
        (&["POST"], r"^/api/auth/stream-ticket$", None),
        (&["POST"], r"^/api/auth/logout$", None),
        (
            &["GET", "PUT", "PATCH", "POST", "DELETE"],
            r"^/api/themes(?:/[a-z0-9-]+(?:/(?:duplicate|export))?)?$",
            None,
        ),
        (
            &["GET", "HEAD"],
            r"^/api/theme-assets/[a-z0-9-]+/[\w.-]+$",
            None,
        ),
        (&["POST"], r"^/api/team/phone-pairing$", None),
        (&["GET"], r"^/api/team/phones$", None),
        (&["DELETE"], r"^/api/team/phones/[\w-]+$", None),
        (
            &["POST"],
            r"^/api/shared-computers/(?:connect|[\w-]+/(?:poll|lease|result|disconnect))$",
            Some(Feature::SharedComputers),
        ),
        (
            &["GET"],
            r"^/api/shared-computers$",
            Some(Feature::SharedComputers),
        ),
        (
            &["GET"],
            r"^/api/shared-computers/[\w-]+/link$",
            Some(Feature::SharedComputers),
        ),
        (&["GET", "PUT", "DELETE"], r"^/api/phones/self$", None),
        (&["GET"], r"^/api/phones/self/jobs$", None),
        (
            &["POST"],
            r"^/api/phones/self/jobs/[\w-]+/(?:lease|result)$",
            None,
        ),
        (
            &["GET", "PUT", "DELETE"],
            r"^/api/push/(?:device|activity)$",
            None,
        ),
        (&["GET"], r"^/api/health$", None),
        (&["GET"], r"^/api/edition$", None),
        (&["GET"], r"^/api/brand$", None),
        (&["GET"], r"^/api/events$", None),
        (&["GET"], r"^/api/bots$", None),
        (&["GET"], r"^/api/bots/[\w-]+$", None),
        (&["GET"], r"^/api/team-map$", None),
        (&["GET"], r"^/api/bots/[\w-]+/slack-management$", None),
        (&["GET"], r"^/api/search$", None),
        (&["GET"], r"^/api/threads/[\w-]+/messages$", None),
        (
            &["GET"],
            r"^/api/threads/[\w-]+/messages/[\w-]+/image$",
            None,
        ),
        (
            &["GET"],
            r"^/api/threads/[\w-]+/messages/[\w-]+/tool$",
            None,
        ),
        (
            &["GET"],
            r"^/api/threads/[\w-]+/messages/[\w-]+/app(?:/download)?$",
            None,
        ),
        (&["GET"], r"^/api/threads/[\w-]+/export$", None),
        (
            &["GET"],
            r"^/api/threads/[\w-]+/evidence(?:\.tar|/[A-Za-z0-9-]{8,64}/step-\d{6,12}\.jpg)?$",
            None,
        ),
        (
            &["GET", "POST"],
            r"^/api/threads/[\w-]+/messages/[\w-]+/file$",
            None,
        ),
        (&["GET"], r"^/api/threads/[\w-]+/job$", None),
        (&["POST"], r"^/api/bots/[\w-]+/messages$", None),
        (&["POST"], r"^/api/stop-line$", None),
        (&["POST"], r"^/api/bots/[\w-]+/messages/[\w-]+/edit$", None),
        (
            &["POST", "DELETE"],
            r"^/api/bots/[\w-]+/setup-request$",
            None,
        ),
        (&["POST"], r"^/api/bots/[\w-]+/active-branch$", None),
        (&["POST"], r"^/api/bots/[\w-]+/compact$", None),
        (&["POST"], r"^/api/bots/[\w-]+/start-fresh$", None),
        (&["POST"], r"^/api/bots/[\w-]+/context$", None),
        (&["POST"], r"^/api/bots/[\w-]+/helper-followup$", None),
        (&["POST"], r"^/api/bots/[\w-]+/interrupt$", None),
        (&["POST"], r"^/api/bots/[\w-]+/read$", None),
        (&["DELETE"], r"^/api/bots/[\w-]+/queue/[\w-]+$", None),
        (&["POST"], r"^/api/bots/[\w-]+/queue/[\w-]+/steer$", None),
        (&["POST"], r"^/api/bots/[\w-]+/tasks$", None),
        (&["POST"], r"^/api/bots/[\w-]+/tasks/[\w-]+/forks$", None),
        (
            &["POST", "PATCH", "DELETE"],
            r"^/api/bots/[\w-]+/tasks/[\w-]+$",
            None,
        ),
        (&["POST"], r"^/api/bots/[\w-]+/tasks/[\w-]+/title$", None),
        (&["PATCH"], r"^/api/bots/[\w-]+/profile$", None),
        (&["PATCH"], r"^/api/bots/[\w-]+$", None),
        (&["POST"], r"^/api/bots$", None),
        (&["DELETE"], r"^/api/bots/[\w-]+$", None),
        (&["PUT"], r"^/api/bots/order$", None),
        (&["POST"], r"^/api/bots/[\w-]+/respond$", None),
        (&["POST"], r"^/api/threads/[\w-]+/respond$", None),
        (&["POST"], r"^/api/threads/[\w-]+/undo$", None),
        (&["GET"], r"^/api/bursts/[\w-]+$", None),
        (
            &["POST"],
            r"^/api/bursts/[\w-]+/(?:run|cancel|retry|edit)$",
            None,
        ),
        (&["PATCH"], r"^/api/bots/[\w-]+/cards/[\w-]+$", None),
        (
            &["POST"],
            r"^/api/bots/[\w-]+/secret-cards/[\w-]+/(?:resume|dismiss)$",
            None,
        ),
        (
            &["POST"],
            r"^/api/bots/[\w-]+/secret-cards/[\w-]+/save$",
            None,
        ),
        (
            &["POST"],
            r"^/api/bots/[\w-]+/sign-in-cards/[\w-]+/(?:done|cancel|save-login)$",
            None,
        ),
        (
            &["GET"],
            r"^/api/bots/[\w-]+/sign-in-cards/[\w-]+/save-login$",
            None,
        ),
        (&["GET"], r"^/api/bots/[\w-]+/browser/live$", None),
        (&["POST"], r"^/api/bots/[\w-]+/browser/action$", None),
        (
            &["GET"],
            r"^/api/bots/[\w-]+/browser/(?:stream|download/[\w-]+)$",
            None,
        ),
        (&["POST"], r"^/api/bots/[\w-]+/browser/upload$", None),
        (&["GET"], r"^/api/bots/[\w-]+/data$", None),
        (&["POST"], r"^/api/bots/[\w-]+/data/page$", None),
        (&["GET"], r"^/api/bots/[\w-]+/data/cards/c_\d+/image$", None),
        (
            &["GET"],
            r"^/api/bots/[\w-]+/connector-cards/[\w-]+/status$",
            None,
        ),
        (
            &["POST"],
            r"^/api/bots/[\w-]+/connector-cards/[\w-]+/(?:resume|dismiss)$",
            None,
        ),
        (
            &["POST"],
            r"^/api/bots/[\w-]+/connector-cards/[\w-]+/authorize$",
            None,
        ),
        (&["POST"], r"^/api/bots/[\w-]+/always-allow$", None),
        (
            &["POST"],
            r"^/api/bots/[\w-]+/apps/[\w-]+/(?:rpc|context)$",
            None,
        ),
        (&["POST"], r"^/api/groups$", None),
        (&["POST"], r"^/api/groups/[\w-]+/messages$", None),
        (&["POST"], r"^/api/groups/[\w-]+/interrupt$", None),
        (
            &["POST"],
            r"^/api/groups/[\w-]+/members/[\w-]+/compact$",
            None,
        ),
        (&["POST"], r"^/api/groups/[\w-]+/read$", None),
        (&["DELETE"], r"^/api/groups/[\w-]+/queue/[\w-]+$", None),
        (&["POST"], r"^/api/groups/[\w-]+/queue/[\w-]+/steer$", None),
        (&["POST"], r"^/api/groups/[\w-]+/tasks$", None),
        (&["POST"], r"^/api/groups/[\w-]+/tasks/[\w-]+/forks$", None),
        (
            &["POST", "PATCH", "DELETE"],
            r"^/api/groups/[\w-]+/tasks/[\w-]+$",
            None,
        ),
        (&["PATCH"], r"^/api/groups/[\w-]+$", None),
        (
            &["POST"],
            r"^/api/threads/[\w-]+/messages/[\w-]+/reactions$",
            None,
        ),
        (&["POST"], r"^/api/attachments$", None),
        (&["GET"], r"^/api/attachments/[\w.-]+$", None),
        (&["DELETE"], r"^/api/attachments/[\w.-]+$", None),
        (&["POST"], r"^/api/files$", None),
        (&["GET"], r"^/api/tts/voices$", None),
        (&["POST"], r"^/api/tts/prepare$", None),
        (&["POST"], r"^/api/tts/speak$", None),
        (&["GET"], r"^/api/routines$", None),
        (&["POST"], r"^/api/routines$", None),
        (&["PATCH", "DELETE"], r"^/api/routines/[\w-]+$", None),
        (&["POST"], r"^/api/routines/[\w-]+/run$", None),
        (
            &["POST"],
            r"^/api/routine-runs/[\w-]+/(?:cancel|seen)$",
            None,
        ),
        (&["POST"], r"^/api/routine-runs/seen-all$", None),
        (&["GET"], r"^/api/webhooks$", None),
        (&["GET"], r"^/api/app-triggers$", None),
        (&["GET"], r"^/api/today$", None),
        (&["GET"], r"^/api/config$", None),
        (&["GET", "PUT"], r"^/api/me$", None),
        (&["PUT"], r"^/api/me/welcome$", None),
        (&["GET", "PUT"], r"^/api/me/away-emails$", None),
        (&["GET"], r"^/api/bots/[\w-]+/memory/mine$", None),
        (
            &["GET", "PUT", "DELETE"],
            r"^/api/bots/[\w-]+/memory/mine/file$",
            None,
        ),
        (
            &["GET", "POST"],
            r"^/api/bots/[\w-]+/tasks/[\w-]+/share$",
            None,
        ),
        (&["GET", "POST"], r"^/api/bots/[\w-]+/memory/team$", None),
        (&["DELETE"], r"^/api/bots/[\w-]+/memory/team/[\w-]+$", None),
        (&["POST"], r"^/api/team-move-in$", None),
        (&["GET"], r"^/api/team/my-connections$", None),
        (
            &["POST"],
            r"^/api/team/my-connections/(?:apps/[\w-]{1,64}/connect|mcp/[a-z][a-z0-9_-]{0,31}/sign-in)$",
            None,
        ),
        (
            &["PUT"],
            r"^/api/team/my-connections/mcp/[a-z][a-z0-9_-]{0,31}/key$",
            None,
        ),
        (
            &["DELETE"],
            r"^/api/team/my-connections/(?:apps/[\w-]{1,64}|mcp/[a-z][a-z0-9_-]{0,31})$",
            None,
        ),
        (&["GET"], r"^/api/vault$", None),
        (&["DELETE"], r"^/api/vault/secrets/[\w-]{1,128}$", None),
        (&["POST"], r"^/api/presence/active$", None),
        (&["POST"], r"^/api/presence/here$", None),
        (&["GET"], r"^/api/needs-you$", None),
        (&["GET"], r"^/api/inbox(?:/count)?$", None),
        (&["POST"], r"^/api/inbox/read-all$", None),
        (&["POST"], r"^/api/inbox/[\w-]+/(?:read|done)$", None),
        (&["GET"], r"^/api/team/people$", None),
        (&["GET"], r"^/api/workspace/banner$", None),
        (&["GET"], r"^/api/announcements$", None),
        (&["GET"], r"^/api/team/people/p_[\w-]{22}/picture$", None),
        (&["PUT"], r"^/api/bots/[\w-]+/reports-to$", None),
        (&["PUT"], r"^/api/bots/[\w-]+/access$", None),
        (&["GET", "POST"], r"^/api/bots/[\w-]+/bot-api$", None),
        (&["POST"], r"^/api/bots/[\w-]+/bot-api/new-key$", None),
        (&["POST"], r"^/api/bots/[\w-]+/access-request$", None),
        (&["GET"], r"^/api/published-apps(?:/framing)?$", None),
        (&["POST"], r"^/api/published-apps/delete$", None),
        (&["GET"], r"^/api/team-files(?:/file)?$", None),
        (&["PUT"], r"^/api/team-files/file$", None),
        (
            &["POST"],
            r"^/api/team-files/(?:folder|rename|delete)$",
            None,
        ),
        (&["GET"], r"^/api/slack/team/bots$", None),
        (
            &["POST"],
            r"^/api/slack/team/messages(?:/[0-9a-f-]{36}/stop)?$",
            None,
        ),
    ];
    raw.iter()
        .map(|&(methods, pattern, feature)| ClientRule {
            methods,
            pattern,
            path: ascii_regex(pattern),
            feature,
        })
        .collect()
});

/// `requiredScope(method, path, features)`.
pub fn required_scope(method: &str, path: &str, features: Features) -> Scope {
    let upper = method.to_uppercase();
    for rule in CLIENT_ALLOW.iter() {
        if let Some(feature) = rule.feature
            && !features.enabled(feature)
        {
            continue;
        }
        if rule.path.is_match(path) && rule.methods.contains(&upper.as_str()) {
            return Scope::Client;
        }
    }
    Scope::Admin
}
