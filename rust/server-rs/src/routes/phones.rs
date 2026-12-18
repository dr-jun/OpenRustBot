//! Paired phones, Team Cloud phone pairing/listing, and USB phone screen routes
//! (`server/routes/phones.ts`, `server/phones/registry.ts`, `server/routes/team-phone.ts`,
//! `server/routes/phone-screen.ts`, F34):
//! - `GET /api/phones`
//! - `GET|PUT|DELETE /api/phones/self`
//! - `GET /api/phones/self/jobs`
//! - `POST /api/phones/self/jobs/{id}/lease`
//! - `POST /api/phones/self/jobs/{id}/result`
//! - `DELETE /api/phones/{key}`
//! - `ANY /api/phones/*` (`404 {"error":"not found"}` with `cache-control: no-store`)
//! - `POST /api/team/phone-pairing`, `GET /api/team/phones`, `DELETE /api/team/phones/{id}`
//!   (personal server has no Cloud team -> `404 {"error":"no route: ..."}`)
//! - `GET /api/usb-phones`, `GET /api/usb-phones/{serial}/stream`
//!   (absent -> `404 {"error":"no route: ..."}` unless `features.usbPhoneTakeover === true`)
//!
//! Not ported (`Answer::NotPorted`, never approximated):
//! - Long-polling `GET /api/phones/self/jobs` for a registered paired phone.
//! - Live ADB USB phone listing and WebSocket scrcpy streaming when
//!   `features.usbPhoneTakeover === true`.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::js::{now_ms, stringify_raw};
use crate::memory_upkeep::json as js_json;
use crate::memory_upkeep::json::Js;
use crate::store::write_atomic_mode;
use crate::turn::App;
use crate::zod;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, DEFAULT_BODY_LIMIT_BYTES, Incoming, refuse};

const SELF_ONLY: &str = "Only a paired phone can register its apps, and only for itself.";
const PHONE_REMOVED_TEXT: &str =
    "This phone was removed on the computer. Pair it again to use its apps.";
const PHONE_ONLINE_MS: i64 = 60_000;
const SEEN_WRITE_MS: i64 = 60_000;
const MAX_PHONES: usize = 20;
const MAX_BLOCKED: usize = 200;
const REGISTER_BODY_LIMIT: usize = 16_384;

const PHONE_CAPABILITIES: &[&str] = &[
    "calendar",
    "reminders",
    "contacts",
    "location",
    "home",
    "messages",
];
const PHONE_PLATFORMS: &[&str] = &["ios", "android"];
const PHONE_JOB_CODES: &[&str] = &[
    "denied",
    "foreground_required",
    "not_found",
    "too_large",
    "unsupported",
    "offline",
    "timeout",
    "turn_ended",
];

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "GET /api/phones",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("phones")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.get_phones(&req)),
    },
    RouteSpec {
        label: "ANY /api/phones",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("phones")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|_app, _req, _| {
            no_store(404, &json!({ "error": "not found" }))
        }),
    },
    RouteSpec {
        label: "GET /api/phones/self",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("phones"), Seg::Lit("self")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_phones_self(&req)),
    },
    RouteSpec {
        label: "PUT /api/phones/self",
        method: Some("PUT"),
        pattern: RoutePattern::Exact(&[Seg::Lit("phones"), Seg::Lit("self")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_phones_self(&req)),
    },
    RouteSpec {
        label: "DELETE /api/phones/self",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("phones"), Seg::Lit("self")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_phones_self(&req)),
    },
    RouteSpec {
        label: "GET /api/phones/self/jobs",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("phones"), Seg::Lit("self"), Seg::Lit("jobs")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_phones_self_jobs(&req)),
    },
    RouteSpec {
        label: "POST /api/phones/self/jobs/{id}/lease",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("phones"),
            Seg::Lit("self"),
            Seg::Lit("jobs"),
            Seg::Id,
            Seg::Lit("lease"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.handle_phones_self_job_action(&req, params[0], "lease")
        }),
    },
    RouteSpec {
        label: "POST /api/phones/self/jobs/{id}/result",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("phones"),
            Seg::Lit("self"),
            Seg::Lit("jobs"),
            Seg::Id,
            Seg::Lit("result"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.handle_phones_self_job_action(&req, params[0], "result")
        }),
    },
    RouteSpec {
        label: "DELETE /api/phones/{key}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("phones"), Seg::Any(4096)]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| app.delete_phone_by_key(&req, params[0])),
    },
    RouteSpec {
        label: "ANY /api/phones/*",
        method: None,
        pattern: RoutePattern::Prefix("/api/phones/"),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.handle_phones_fallback(&req)),
    },
    RouteSpec {
        label: "POST /api/team/phone-pairing",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("team"), Seg::Lit("phone-pairing")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|_app, req, _| {
            refuse(404, &format!("no route: {} {}", req.method, req.path))
        }),
    },
    RouteSpec {
        label: "GET /api/team/phones",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("team"), Seg::Lit("phones")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_app, req, _| {
            refuse(404, &format!("no route: {} {}", req.method, req.path))
        }),
    },
    RouteSpec {
        label: "DELETE /api/team/phones/{id}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("team"), Seg::Lit("phones"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_app, req, _| {
            refuse(404, &format!("no route: {} {}", req.method, req.path))
        }),
    },
    RouteSpec {
        label: "GET /api/usb-phones",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("usb-phones")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.handle_usb_phones(&req, None)),
    },
    RouteSpec {
        label: "GET /api/usb-phones/{serial}/stream",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("usb-phones"), Seg::Any(64), Seg::Lit("stream")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, params| {
            app.handle_usb_phones(&req, Some(params[0]))
        }),
    },
];

#[derive(Debug, Clone)]
struct PhoneRecord {
    key: String,
    owner: String,
    registration: Value,
    install_id: String,
    registered_at: i64,
    seen: i64,
    last_used_at: Option<i64>,
}

/// Persistent paired-phone registry (`<dataDir>/phones.json`, `server/phones/registry.ts`).
pub(crate) struct PhoneRegistry {
    file: PathBuf,
    phones: Vec<PhoneRecord>,
    written: HashMap<String, i64>,
    removed: VecDeque<String>,
    removal_pending: bool,
}

impl PhoneRegistry {
    pub(crate) fn open(data_dir: &Path) -> Self {
        let file = data_dir.join("phones.json");
        let mut reg = Self {
            file,
            phones: Vec::new(),
            written: HashMap::new(),
            removed: VecDeque::new(),
            removal_pending: false,
        };
        reg.load();
        reg
    }

    fn load(&mut self) {
        let Ok(raw) = fs::read_to_string(&self.file) else {
            return;
        };
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) else {
            return;
        };
        if obj.get("version").and_then(Value::as_u64) != Some(1) {
            return;
        }
        let Some(phones_arr) = obj.get("phones").and_then(Value::as_array) else {
            return;
        };
        if phones_arr.len() > 200 {
            return;
        }
        let mut loaded_phones = Vec::new();
        for item in phones_arr {
            let Some(m) = item.as_object() else {
                return;
            };
            let Some(key) = m.get("key").and_then(Value::as_str) else {
                return;
            };
            let Some(owner) = m.get("owner").and_then(Value::as_str) else {
                return;
            };
            let Some(reg) = m.get("registration") else {
                return;
            };
            let Some(install_id) = reg.get("installId").and_then(Value::as_str) else {
                return;
            };
            let Some(registered_at) = m.get("registeredAt").and_then(Value::as_i64) else {
                return;
            };
            let Some(seen) = m.get("seen").and_then(Value::as_i64) else {
                return;
            };
            let last_used_at = match m.get("lastUsedAt") {
                Some(Value::Null) | None => None,
                Some(v) => v.as_i64(),
            };
            loaded_phones.push(PhoneRecord {
                key: key.to_owned(),
                owner: owner.to_owned(),
                registration: reg.clone(),
                install_id: install_id.to_owned(),
                registered_at,
                seen,
                last_used_at,
            });
        }
        let mut loaded_blocked = VecDeque::new();
        if let Some(blocked) = obj.get("blocked") {
            let Some(arr) = blocked.as_array() else {
                return;
            };
            if arr.len() > MAX_BLOCKED {
                return;
            }
            for item in arr {
                let Some(k) = item.as_str() else {
                    return;
                };
                if !loaded_blocked.iter().any(|existing| existing == k) {
                    loaded_blocked.push_back(k.to_owned());
                }
            }
        }
        self.phones = loaded_phones;
        self.removed = loaded_blocked;
    }

    fn save(&mut self, required: bool) -> Result<(), String> {
        let phones_json: Vec<Value> = self
            .phones
            .iter()
            .map(|p| {
                json!({
                    "key": p.key,
                    "owner": p.owner,
                    "registration": p.registration,
                    "registeredAt": p.registered_at,
                    "seen": p.seen,
                    "lastUsedAt": p.last_used_at,
                })
            })
            .collect();
        let blocked_json: Vec<Value> = self
            .removed
            .iter()
            .map(|k| Value::String(k.clone()))
            .collect();
        let payload = format!(
            "{}\n",
            stringify_raw(&json!({
                "version": 1,
                "phones": phones_json,
                "blocked": blocked_json,
            }))
        );
        match write_atomic_mode(&self.file, &payload, 0o600) {
            Ok(()) => {
                self.removal_pending = false;
                Ok(())
            }
            Err(err) => {
                if required {
                    Err(err)
                } else {
                    Ok(())
                }
            }
        }
    }

    fn seen(&mut self, key: &str, at: i64) {
        let Some(phone) = self.phones.iter_mut().find(|p| p.key == key) else {
            return;
        };
        phone.seen = at;
        if at - self.written.get(key).copied().unwrap_or(0) < SEEN_WRITE_MS {
            return;
        }
        self.written.insert(key.to_owned(), at);
        let _ = self.save(false);
    }

    fn get(&self, key: &str) -> Option<&PhoneRecord> {
        self.phones.iter().find(|p| p.key == key)
    }

    fn register(
        &mut self,
        key: &str,
        owner: &str,
        install_id: String,
        registration: Value,
        at: i64,
    ) -> Result<(), (u16, &'static str)> {
        if self.removed.iter().any(|k| k == key) {
            return Err((403, PHONE_REMOVED_TEXT));
        }
        let same_idx = self.phones.iter().position(|p| p.key == key);
        let twin_idx = self
            .phones
            .iter()
            .position(|p| p.key != key && p.owner == owner && p.install_id == install_id);
        let previous = same_idx.or(twin_idx).map(|idx| {
            (
                self.phones[idx].registered_at,
                self.phones[idx].last_used_at,
            )
        });
        if previous.is_none() && self.phones.len() >= MAX_PHONES {
            return Err((409, "Too many phones"));
        }
        if let Some(tidx) = twin_idx {
            let removed_twin = self.phones.remove(tidx);
            self.written.remove(&removed_twin.key);
        }
        let record = PhoneRecord {
            key: key.to_owned(),
            owner: owner.to_owned(),
            registration,
            install_id,
            registered_at: previous.map_or(at, |(r, _)| r),
            seen: at,
            last_used_at: previous.and_then(|(_, l)| l),
        };
        if let Some(existing) = self.phones.iter_mut().find(|p| p.key == key) {
            *existing = record;
        } else {
            self.phones.push(record);
        }
        self.written.insert(key.to_owned(), at);
        let _ = self.save(false);
        Ok(())
    }

    fn remove(&mut self, key: &str, block: bool) -> Result<bool, String> {
        let before = self.phones.len();
        self.phones.retain(|p| p.key != key);
        let removed = self.phones.len() != before;
        if removed {
            self.written.remove(key);
        }
        let valid_key = !key.is_empty() && zod::code_points(key) <= 300;
        let blocking = block && valid_key && !self.removed.iter().any(|k| k == key);
        if blocking {
            self.removed.push_back(key.to_owned());
            while self.removed.len() > MAX_BLOCKED {
                self.removed.pop_front();
            }
        }
        if removed || blocking {
            self.removal_pending = true;
        }
        if self.removal_pending {
            self.save(true)?;
        }
        Ok(removed)
    }

    pub(crate) fn list_all(&self, at: i64) -> Vec<Value> {
        self.list(None, at)
    }

    fn list(&self, owner: Option<&str>, at: i64) -> Vec<Value> {
        let mut items: Vec<&PhoneRecord> = self
            .phones
            .iter()
            .filter(|p| owner.is_none_or(|o| p.owner == o))
            .collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.seen));
        items
            .into_iter()
            .map(|p| {
                json!({
                    "key": p.key,
                    "registration": p.registration,
                    "registeredAt": p.registered_at,
                    "seen": p.seen,
                    "lastUsedAt": p.last_used_at,
                    "online": at - p.seen < PHONE_ONLINE_MS,
                    "busy": false,
                })
            })
            .collect()
    }
}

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

fn phone_key_of(req: &Incoming<'_>) -> Option<String> {
    if req.is_paired_session {
        req.session_id.as_ref().map(|sid| format!("session:{sid}"))
    } else {
        req.companion_device
            .as_ref()
            .map(|dev| format!("companion:{dev}"))
    }
}

fn owner_of(req: &Incoming<'_>) -> Option<&'static str> {
    if req.is_service || !req.is_admin {
        None
    } else {
        Some("owner")
    }
}

fn session_is_live(req: &Incoming<'_>) -> bool {
    req.session_live.as_ref().is_none_or(|check| check())
}

fn is_valid_install_id(s: &str) -> bool {
    (8..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn parse_phone_registration(raw: &Js) -> Option<(String, Value)> {
    let Js::Obj(entries) = raw else {
        return None;
    };
    let install_id = match zod::own(entries, "installId") {
        Some(Js::Str(s)) if is_valid_install_id(s) => s.clone(),
        _ => return None,
    };
    let name = match zod::own(entries, "name") {
        Some(Js::Str(s)) if !s.is_empty() && zod::code_points(s) <= 120 => s.clone(),
        _ => return None,
    };
    let platform = match zod::own(entries, "platform") {
        Some(Js::Str(s)) if PHONE_PLATFORMS.contains(&s.as_str()) => s.clone(),
        _ => return None,
    };
    let app_version = match zod::own(entries, "appVersion") {
        Some(Js::Str(s)) if zod::code_points(s) <= 40 => s.clone(),
        _ => return None,
    };
    let time_zone = match zod::own(entries, "timeZone") {
        Some(Js::Str(s)) if zod::code_points(s) <= 64 => s.clone(),
        _ => return None,
    };
    let Some(Js::Obj(cap_entries)) = zod::own(entries, "capabilities") else {
        return None;
    };
    let mut caps = Map::new();
    for key in zod::keys(cap_entries) {
        if !PHONE_CAPABILITIES.contains(&key) {
            continue;
        }
        match zod::own(cap_entries, key) {
            Some(Js::Str(v)) if !v.is_empty() && zod::code_points(v) <= 32 => {
                caps.insert(key.to_owned(), Value::String(v.clone()));
            }
            _ => return None,
        }
    }
    let reg = json!({
        "installId": install_id,
        "name": name,
        "platform": platform,
        "appVersion": app_version,
        "timeZone": time_zone,
        "capabilities": Value::Object(caps),
    });
    Some((install_id, reg))
}

fn is_valid_job_outcome(raw: &Js) -> bool {
    let Js::Obj(entries) = raw else {
        return false;
    };
    match zod::own(entries, "ok") {
        Some(Js::Bool(true)) => true,
        Some(Js::Bool(false)) => {
            let Some(Js::Str(err)) = zod::own(entries, "error") else {
                return false;
            };
            if zod::code_points(err) > 2000 {
                return false;
            }
            if let Some(code) = zod::own(entries, "code")
                && let Js::Str(s) = code
            {
                let _ = PHONE_JOB_CODES.contains(&s.as_str());
            }
            true
        }
        _ => false,
    }
}

fn decode_uri_component(raw: &str) -> Result<String, ()> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(());
            }
            let hi = (bytes[i + 1] as char).to_digit(16).ok_or(())?;
            let lo = (bytes[i + 2] as char).to_digit(16).ok_or(())?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

fn parse_js_no_store(req: &Incoming<'_>, limit: usize) -> Result<Js, Answer> {
    let slice = req.body_slice();
    if slice.exceeds(limit) {
        return Err(no_store(413, &json!({ "error": "body too large" })));
    }
    let text = String::from_utf8_lossy(slice.bytes);
    if text.is_empty() {
        return Ok(Js::Obj(Vec::new()));
    }
    js_json::parse(&text).ok_or_else(|| no_store(400, &json!({ "error": "invalid JSON body" })))
}

fn is_usb_serial(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

impl App {
    fn get_phones(&self, req: &Incoming<'_>) -> Answer {
        if !req.is_admin {
            return no_store(
                403,
                &json!({
                    "error": "Only the owner or an admin can list phones.",
                    "errorKey": "serverError.phone.list",
                }),
            );
        }
        let owner = owner_of(req);
        let phones = self.phones().list(owner, now_ms());
        no_store(200, &json!({ "phones": phones }))
    }

    fn require_self_phone(&self, req: &Incoming<'_>) -> Result<(String, &'static str), Answer> {
        if !session_is_live(req) {
            return Err(no_store(401, &json!({ "error": "Session expired" })));
        }
        let key = phone_key_of(req);
        let owner = owner_of(req);
        match (key, owner) {
            (Some(k), Some(o)) => {
                self.phones().seen(&k, now_ms());
                Ok((k, o))
            }
            _ => Err(no_store(403, &json!({ "error": SELF_ONLY }))),
        }
    }

    fn handle_phones_self(&self, req: &Incoming<'_>) -> Answer {
        let (key, owner) = match self.require_self_phone(req) {
            Ok(v) => v,
            Err(ans) => return ans,
        };
        match req.method {
            "GET" => {
                let at = now_ms();
                let found = self
                    .phones()
                    .list(Some(owner), at)
                    .into_iter()
                    .find(|p| p.get("key").and_then(Value::as_str) == Some(key.as_str()));
                no_store(200, &json!({ "phone": found }))
            }
            "DELETE" => {
                let removed = match self.phones().remove(&key, false) {
                    Ok(v) => v,
                    Err(err) => return super::failed(err),
                };
                no_store(200, &json!({ "removed": removed }))
            }
            "PUT" => {
                if !is_json_content_type(req.content_type.as_deref()) {
                    return no_store(415, &json!({ "error": "JSON required" }));
                }
                let raw = match parse_js_no_store(req, REGISTER_BODY_LIMIT) {
                    Ok(v) => v,
                    Err(ans) => return ans,
                };
                if !session_is_live(req) {
                    return no_store(401, &json!({ "error": "Session expired" }));
                }
                let Some((install_id, reg)) = parse_phone_registration(&raw) else {
                    return no_store(400, &json!({ "error": "Invalid phone registration" }));
                };
                let at = now_ms();
                let mut phones = self.phones();
                if let Err((status, msg)) = phones.register(&key, owner, install_id, reg, at) {
                    return no_store(status, &json!({ "error": msg }));
                }
                let phone = phones
                    .list(Some(owner), at)
                    .into_iter()
                    .find(|p| p.get("key").and_then(Value::as_str) == Some(key.as_str()));
                no_store(200, &json!({ "phone": phone }))
            }
            _ => no_store(404, &json!({ "error": "not found" })),
        }
    }

    fn handle_phones_self_jobs(&self, req: &Incoming<'_>) -> Answer {
        let (key, _owner) = match self.require_self_phone(req) {
            Ok(v) => v,
            Err(ans) => return ans,
        };
        if self.phones().get(&key).is_none() {
            return no_store(404, &json!({ "error": "Register this phone first" }));
        }
        Answer::NotPorted("long-poll phone job queue (F34)".into())
    }

    fn handle_phones_self_job_action(
        &self,
        req: &Incoming<'_>,
        _job_id: &str,
        action: &str,
    ) -> Answer {
        if let Err(ans) = self.require_self_phone(req) {
            return ans;
        }
        if action == "lease" {
            return no_store(200, &json!({ "active": false }));
        }
        if !is_json_content_type(req.content_type.as_deref()) {
            return no_store(415, &json!({ "error": "JSON required" }));
        }
        let raw = match parse_js_no_store(req, DEFAULT_BODY_LIMIT_BYTES) {
            Ok(v) => v,
            Err(ans) => return ans,
        };
        if !is_valid_job_outcome(&raw) {
            return no_store(
                400,
                &json!({ "error": "Send { ok: true, result } or { ok: false, error, code? }." }),
            );
        }
        no_store(200, &json!({ "ok": true }))
    }

    fn delete_phone_by_key(&self, req: &Incoming<'_>, raw_key: &str) -> Answer {
        if !req.is_admin {
            return no_store(
                403,
                &json!({
                    "error": "Only the owner or an admin can remove phones.",
                    "errorKey": "serverError.phone.remove",
                }),
            );
        }
        let Ok(key) = decode_uri_component(raw_key) else {
            return no_store(400, &json!({ "error": "URI malformed" }));
        };
        let removed = match self.phones().remove(&key, true) {
            Ok(v) => v,
            Err(err) => return super::failed(err),
        };
        no_store(200, &json!({ "removed": removed }))
    }

    fn handle_phones_fallback(&self, req: &Incoming<'_>) -> Answer {
        if (req.path == "/api/phones/self" || req.path.starts_with("/api/phones/self/"))
            && let Err(ans) = self.require_self_phone(req)
        {
            return ans;
        }
        no_store(404, &json!({ "error": "not found" }))
    }

    fn handle_usb_phones(&self, req: &Incoming<'_>, serial: Option<&str>) -> Answer {
        if let Some(s) = serial
            && !is_usb_serial(s)
        {
            return refuse(404, &format!("no route: {} {}", req.method, req.path));
        }
        let cfg = self.live_config_json();
        let enabled = cfg
            .pointer("/features/usbPhoneTakeover")
            .and_then(Value::as_bool)
            == Some(true);
        if !enabled {
            return refuse(404, &format!("no route: {} {}", req.method, req.path));
        }
        if req.method != "GET" {
            return no_store(405, &json!({ "error": "method not allowed" }));
        }
        if serial.is_some() {
            return no_store(426, &json!({ "error": "WebSocket upgrade required" }));
        }
        Answer::NotPorted("USB phone adb discovery (F34)".into())
    }
}
