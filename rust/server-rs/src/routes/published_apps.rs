//! Published apps, published pages, and custom domain settings routes (`server/routes/published-apps.ts`,
//! `server/routes/published-pages.ts`, `server/routes/custom-domain.ts`, F31):
//! - `GET /api/settings/custom-domain`
//! - `POST /api/settings/custom-domain`
//! - `DELETE /api/settings/custom-domain`
//! - `GET /api/published-apps`
//! - `GET /api/published-apps/framing`
//! - `POST /api/published-apps/delete`
//! - `POST /api/published-pages/{pageId}/unpublish`
//! - `POST /api/threads/{threadId}/messages/{messageId}/app/publish`
//!
//! `GET /.well-known/openmausbot/domain-check/{hex64}` is public and handled directly at the
//! front door (`rust/app/src/units/mod.rs`).
//!
//! Not ported (`Answer::NotPorted`, never approximated):
//! - Live DNS + HTTPS verification of a new custom domain (`POST /api/settings/custom-domain`
//!   with a syntactically valid public domain).
//! - Outbound HTTP framing header checks (`GET /api/published-apps/framing` on a valid Netlify,
//!   mausbot.page, or listed app URL).
//! - Remote unpublish/delete calls to Netlify or the MausBot pages worker on an existing
//!   published item (`POST /api/published-apps/delete` for a listed id; `POST .../app/publish`
//!   when desktop-managed with a stored chat app).

use std::fs;
use std::net::Ipv4Addr;
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::js::{get_str, stringify_raw};
use crate::memory_upkeep::json as js_json;
use crate::memory_upkeep::json::Js;
use crate::turn::App;
use crate::visibility::VisibleSet;
use crate::zod::{self, Number};

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, json_answer, param, refuse};

const CUSTOM_DOMAIN_BODY_LIMIT: usize = 4_096;
const PUBLISHED_APPS_BODY_LIMIT: usize = 4_096;
const MAX_LISTED: usize = 500;
const SELF_HOSTED_PAGES_MSG: &str = "Publishing pages isn't available on self-hosted servers yet.";
const SIGN_IN_PAGES_MSG: &str = "Publishing a page needs a MausBot account. Sign in to MausBot in the app's Settings, then ask again.";

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "GET /api/settings/custom-domain",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("settings"), Seg::Lit("custom-domain")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, _req, _| app.get_custom_domain()),
    },
    RouteSpec {
        label: "DELETE /api/settings/custom-domain",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("settings"), Seg::Lit("custom-domain")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.delete_custom_domain(&req)),
    },
    RouteSpec {
        label: "POST /api/settings/custom-domain",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("settings"), Seg::Lit("custom-domain")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.post_custom_domain(&req)),
    },
    RouteSpec {
        label: "GET /api/published-apps",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("published-apps")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.get_published_apps(&req)),
    },
    RouteSpec {
        label: "GET /api/published-apps/framing",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("published-apps"), Seg::Lit("framing")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.get_published_apps_framing(&req)),
    },
    RouteSpec {
        label: "POST /api/published-apps/delete",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("published-apps"), Seg::Lit("delete")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.post_published_apps_delete(&req)),
    },
    RouteSpec {
        label: "POST /api/published-pages/{pageId}/unpublish",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("published-pages"),
            Seg::Any(63),
            Seg::Lit("unpublish"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, _req, params| {
            app.post_published_page_unpublish(params[0])
        }),
    },
    RouteSpec {
        label: "POST /api/threads/{threadId}/messages/{messageId}/app/publish",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("threads"),
            Seg::Id,
            Seg::Lit("messages"),
            Seg::Id,
            Seg::Lit("app"),
            Seg::Lit("publish"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, params| {
            app.post_thread_app_publish(&req, params[0], params[1])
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

fn is_json_content_type(ct: Option<&str>) -> bool {
    let Some(raw) = ct else {
        return false;
    };
    let lower = raw.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("application/json") else {
        return false;
    };
    rest.is_empty()
        || !rest
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn is_page_id(s: &str) -> bool {
    (20..=63).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

fn is_dns_label(part: &str) -> bool {
    if part.is_empty() || part.len() > 63 {
        return false;
    }
    let bytes = part.as_bytes();
    let ok_edge = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if !ok_edge(bytes[0]) || !ok_edge(*bytes.last().unwrap_or(&0)) {
        return false;
    }
    bytes.iter().all(|&b| ok_edge(b) || b == b'-')
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    let excluded = a == 0
        || a == 10
        || (a == 100 && (64..=127).contains(&b))
        || a == 127
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 192 && b == 88 && c == 99)
        || (a == 192 && b == 168)
        || (a == 198 && (18..=19).contains(&b))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224;
    !excluded
}

/// `normalizeCustomDomain(raw)` (`server/custom-domain.ts:24-42`).
pub(crate) fn normalize_custom_domain(raw: &str) -> Result<String, &'static str> {
    let value = raw.trim();
    if value.is_empty()
        || value.len() > 512
        || value.chars().any(|ch| {
            ch.is_whitespace()
                || (ch as u32) <= 0x1f
                || ch as u32 == 0x7f
                || matches!(ch, '\\' | '?' | '#' | '@' | '%')
        })
    {
        return Err(
            "Enter a domain such as bots.yourcompany.com, without a path, password, or pairing code.",
        );
    }
    let candidate = if value.contains("://") {
        value.to_owned()
    } else {
        format!("https://{value}")
    };
    let invalid = "Use a public domain with HTTPS on port 443, without a path or pairing code.";
    let Ok(parsed) = url::Url::parse(&candidate) else {
        return Err(invalid);
    };
    if parsed.scheme() != "https"
        || parsed.port().is_some()
        || parsed.path() != "/"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(invalid);
    }
    let Some(host_raw) = parsed.host_str() else {
        return Err(invalid);
    };
    let host = host_raw.to_ascii_lowercase();
    let host = host.strip_suffix('.').unwrap_or(&host);
    if host.starts_with('[')
        || host.parse::<Ipv4Addr>().is_ok()
        || host.len() > 253
        || !host.contains('.')
        || !host.split('.').all(is_dns_label)
    {
        return Err(invalid);
    }
    let last_label = host.rsplit('.').next().unwrap_or("");
    if matches!(
        last_label,
        "localhost" | "local" | "internal" | "invalid" | "test"
    ) {
        return Err(invalid);
    }
    Ok(format!("https://{host}"))
}

fn is_netlify_site_url(value: &str) -> bool {
    let Ok(parsed) = url::Url::parse(value) else {
        return false;
    };
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
    {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    let Some(sub) = lower.strip_suffix(".netlify.app") else {
        return false;
    };
    is_dns_label(sub)
}

fn is_published_page_url(value: &str) -> bool {
    let Ok(parsed) = url::Url::parse(value) else {
        return false;
    };
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
    {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    let Some(sub) = lower.strip_suffix(".mausbot.page") else {
        return false;
    };
    is_page_id(sub)
}

#[derive(Clone)]
struct PublishedPageRecord {
    page_id: String,
    url: String,
    title: String,
    bot_id: String,
    cards: Vec<String>,
    updated_at: i64,
}

fn read_published_pages(data_dir: &Path) -> Vec<PublishedPageRecord> {
    let path = data_dir.join("published-pages.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    if obj.get("version").and_then(Value::as_u64) != Some(1) {
        return Vec::new();
    }
    let Some(pages) = obj.get("pages").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in pages {
        let Some(m) = item.as_object() else {
            continue;
        };
        let Some(page_id) = m.get("pageId").and_then(Value::as_str) else {
            continue;
        };
        if !is_page_id(page_id) {
            continue;
        }
        let Some(url) = m.get("url").and_then(Value::as_str) else {
            continue;
        };
        let Some(bot_id) = m.get("botId").and_then(Value::as_str) else {
            continue;
        };
        let title = m
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let updated_at = m.get("updatedAt").and_then(Value::as_i64).unwrap_or(0);
        let cards = m
            .get("cards")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|c| c.get("threadId").and_then(Value::as_str).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        out.push(PublishedPageRecord {
            page_id: page_id.to_owned(),
            url: url.to_owned(),
            title,
            bot_id: bot_id.to_owned(),
            cards,
            updated_at,
        });
    }
    out
}

fn parse_js_limited(req: &Incoming<'_>, limit: usize) -> Result<Js, Answer> {
    let slice = req.body_slice();
    if slice.exceeds(limit) {
        return Err(refuse(413, "body too large"));
    }
    let text = String::from_utf8_lossy(slice.bytes);
    if text.is_empty() {
        return Ok(Js::Obj(Vec::new()));
    }
    js_json::parse(&text).ok_or_else(|| refuse(400, "invalid JSON body"))
}

impl App {
    fn custom_domain_status_value(&self) -> Value {
        let cfg = self.live_config_json();
        let saved = if self.desktop_managed {
            None
        } else {
            cfg.get("customDomain")
                .and_then(Value::as_str)
                .and_then(|s| normalize_custom_domain(s).ok())
        };
        let env = self.config_env_snapshot();
        let fallback_url = env
            .get("OMB_PUBLIC_URL")
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty());
        let public_url = saved.clone().or_else(|| fallback_url.clone());
        let webhook_port = env
            .get("OMB_WEBHOOK_PORT")
            .and_then(|s| s.trim().parse::<u16>().ok())
            .filter(|&p| p > 0)
            .map_or_else(|| u32::from(self.port) + 1, u32::from);
        let server_ipv4 = if self.desktop_managed {
            None
        } else {
            env.get("OMB_PUBLIC_IPV4")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .and_then(|s| s.parse::<Ipv4Addr>().ok())
                .filter(|ip| is_public_ipv4(*ip))
                .map(|ip| ip.to_string())
        };
        json!({
            "customDomain": saved,
            "publicUrl": public_url,
            "fallbackUrl": fallback_url,
            "supported": !self.desktop_managed,
            "appPort": self.port,
            "webhookPort": webhook_port,
            "serverIpv4": server_ipv4,
        })
    }

    fn get_custom_domain(&self) -> Answer {
        no_store(200, &self.custom_domain_status_value())
    }

    fn delete_custom_domain(&self, req: &Incoming<'_>) -> Answer {
        if self.desktop_managed {
            return no_store(
                409,
                &json!({ "error": "Custom domains are configured on a self-hosted OpenMausBot server, not the desktop companion." }),
            );
        }
        if !is_json_content_type(req.content_type.as_deref()) {
            return no_store(
                415,
                &json!({ "error": "content-type must be application/json" }),
            );
        }
        if let Err(err) = self.save_custom_domain_origin("") {
            return super::failed(err);
        }
        no_store(200, &self.custom_domain_status_value())
    }

    fn post_custom_domain(&self, req: &Incoming<'_>) -> Answer {
        if self.desktop_managed {
            return no_store(
                409,
                &json!({ "error": "Custom domains are configured on a self-hosted OpenMausBot server, not the desktop companion." }),
            );
        }
        if !is_json_content_type(req.content_type.as_deref()) {
            return no_store(
                415,
                &json!({ "error": "content-type must be application/json" }),
            );
        }
        let body = match super::read_body_limited(req.body_slice(), CUSTOM_DOMAIN_BODY_LIMIT) {
            Ok(v) => v,
            Err(Answer::Json(status, raw)) => {
                return Answer::Bytes {
                    status,
                    headers: vec![
                        ("cache-control".into(), "no-store".into()),
                        ("content-type".into(), "application/json".into()),
                    ],
                    body: raw.into_bytes(),
                };
            }
            Err(other) => return other,
        };
        let Some(domain) = body.get("domain").and_then(Value::as_str) else {
            return no_store(400, &json!({ "error": "Enter your domain name." }));
        };
        if let Err(msg) = normalize_custom_domain(domain) {
            return no_store(400, &json!({ "error": msg }));
        }
        Answer::NotPorted("live DNS/HTTPS custom domain verification (F31)".into())
    }

    fn visible_published_apps(&self, req: &Incoming<'_>) -> Vec<Value> {
        let store = self.store();
        let visible = VisibleSet::new(&store.bots, req.viewer.clone());
        let bot_names: std::collections::HashMap<String, String> = store
            .bots
            .iter()
            .filter_map(|b| {
                Some((
                    get_str(b, "id")?.to_owned(),
                    get_str(b, "name").unwrap_or("").to_owned(),
                ))
            })
            .collect();
        let can_delete = visible.everything();
        let mut pages = read_published_pages(self.data_dir());
        pages.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        let mut apps = Vec::new();
        for page in pages {
            let bot_visible =
                visible.everything() || store.bot(&page.bot_id).is_some_and(|b| visible.bot(b));
            if !bot_visible {
                continue;
            }
            let thread_id = page.cards.last().cloned();
            if !visible.everything() && thread_id.is_none() {
                continue;
            }
            let bot_name = bot_names.get(&page.bot_id).cloned().unwrap_or_default();
            let title = if page.title.is_empty() {
                page.page_id.clone()
            } else {
                page.title
            };
            let mut item = Map::new();
            item.insert("id".into(), Value::String(format!("page-{}", page.page_id)));
            item.insert("source".into(), Value::String("page".into()));
            item.insert("title".into(), Value::String(title));
            item.insert("url".into(), Value::String(page.url));
            item.insert("bot".into(), json!({ "id": page.bot_id, "name": bot_name }));
            item.insert("publishedAt".into(), json!(page.updated_at));
            item.insert("access".into(), Value::String("link".into()));
            if let Some(tid) = thread_id {
                item.insert("threadId".into(), Value::String(tid));
            }
            item.insert("canDelete".into(), Value::Bool(can_delete));
            apps.push(Value::Object(item));
            if apps.len() >= MAX_LISTED {
                break;
            }
        }
        apps
    }

    fn get_published_apps(&self, req: &Incoming<'_>) -> Answer {
        let apps = self.visible_published_apps(req);
        json_answer(200, json!({ "apps": apps }))
    }

    fn get_published_apps_framing(&self, req: &Incoming<'_>) -> Answer {
        let page = param(req.query, "url").unwrap_or_default();
        let origin = param(req.query, "origin").unwrap_or_default();
        if page.is_empty() || origin.is_empty() {
            return refuse(400, "url and origin are required.");
        }
        let listed = if is_netlify_site_url(&page) || is_published_page_url(&page) {
            true
        } else if let Ok(asked) = url::Url::parse(&page) {
            self.visible_published_apps(req).iter().any(|app| {
                let Some(app_url) = app.get("url").and_then(Value::as_str) else {
                    return false;
                };
                if app_url.is_empty() {
                    return false;
                }
                let Ok(base) = url::Url::parse(app_url) else {
                    return false;
                };
                asked.origin() == base.origin() && asked.path().starts_with(base.path())
            })
        } else {
            false
        };
        if !listed {
            return refuse(404, "No such published app.");
        }
        Answer::NotPorted("remote framing header check for published app (F31)".into())
    }

    fn post_published_apps_delete(&self, req: &Incoming<'_>) -> Answer {
        let raw = match parse_js_limited(req, PUBLISHED_APPS_BODY_LIMIT) {
            Ok(v) => v,
            Err(ans) => return ans,
        };
        let Js::Obj(entries) = &raw else {
            return refuse(400, "Delete takes id, the published app to delete.");
        };
        let unknown = zod::unknown_keys(entries, &["id"]);
        let id = match zod::own(entries, "id") {
            Some(Js::Str(s))
                if !s.is_empty() && zod::code_points(s) <= 300 && unknown.is_empty() =>
            {
                s.clone()
            }
            _ => return refuse(400, "Delete takes id, the published app to delete."),
        };
        let apps = self.visible_published_apps(req);
        let Some(found) = apps
            .iter()
            .find(|a| a.get("id").and_then(Value::as_str) == Some(id.as_str()))
        else {
            return json_answer(
                404,
                json!({ "error": "No such published app.", "code": "gone" }),
            );
        };
        if found.get("canDelete").and_then(Value::as_bool) != Some(true) {
            return json_answer(
                403,
                json!({ "error": "This app isn't yours to delete.", "code": "forbidden" }),
            );
        }
        Answer::NotPorted("deleting remote published app (F31)".into())
    }

    fn post_published_page_unpublish(&self, page_id: &str) -> Answer {
        if !is_page_id(page_id) {
            return Answer::Pass;
        }
        if !self.desktop_managed {
            return refuse(503, SELF_HOSTED_PAGES_MSG);
        }
        refuse(403, SIGN_IN_PAGES_MSG)
    }

    fn post_thread_app_publish(
        &self,
        req: &Incoming<'_>,
        thread_id: &str,
        message_id: &str,
    ) -> Answer {
        let has_bot = self.store().bot_by_thread(thread_id).is_some();
        if !has_bot {
            return json_answer(
                404,
                json!({
                    "error": "Pages from a room or a closed conversation can't be published here.",
                    "errorKey": "serverError.page.roomOrClosed",
                }),
            );
        }
        let raw = match parse_js_limited(req, PUBLISHED_APPS_BODY_LIMIT) {
            Ok(v) => v,
            Err(ans) => return ans,
        };
        let Js::Obj(entries) = &raw else {
            return refuse(
                400,
                "Publish takes an optional rev, the version to publish.",
            );
        };
        let unknown = zod::unknown_keys(entries, &["rev"]);
        if !unknown.is_empty() {
            return refuse(
                400,
                "Publish takes an optional rev, the version to publish.",
            );
        }
        if let Some(rev) = zod::own(entries, "rev") {
            let spec = Number {
                int: true,
                min: Some((0.0, true)),
                max: Some((1_000_000.0, true)),
            };
            if !spec.issues(Some(rev)).is_empty() {
                return refuse(
                    400,
                    "Publish takes an optional rev, the version to publish.",
                );
            }
        }
        let is_app_message = self
            .store()
            .messages_for(thread_id)
            .map(|msgs| {
                msgs.iter().any(|m| {
                    m.get("id").and_then(Value::as_str) == Some(message_id)
                        && m.get("kind").and_then(Value::as_str) == Some("app")
                })
            })
            .unwrap_or(false);
        if !is_app_message {
            return json_answer(
                404,
                json!({
                    "error": "That page is not in this conversation.",
                    "errorKey": "serverError.page.notHere",
                }),
            );
        }
        if !self.desktop_managed {
            return refuse(503, SELF_HOSTED_PAGES_MSG);
        }
        Answer::NotPorted("publishing chat app page to MausBot pages worker (F31)".into())
    }
}
