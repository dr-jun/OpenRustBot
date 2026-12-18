//! Who writes the data directory (ADR-011).
//!
//! A data directory has one writer (ADR-009). Rust is that writer when nothing says otherwise: the
//! store of `openrustbot-server` opens the directory, and the original is started on a directory of
//! its own. The original stays the writer when
//!
//! - a kill switch asks for it (`RUST_ANYTHING_UNIT_OPENRUSTBOT_SERVER`, `_OPENMAUSBOT_STORAGE`,
//!   `_STORAGE` or `_RUNTIME` set to `original`): the store and the turn runtime move together;
//! - the deployment is not a personal self-hosted place (`crate::owner::personal_place`);
//! - another process holds the directory's lease;
//! - the directory holds something the Rust store does not keep yet (rooms);
//! - its `config.json` names an engine Rust cannot run as the original does: any driver but
//!   `claudeAgent`, and any `claudeAgent` but the verification fixture, because what a real engine is
//!   given (system prompt, tools, hooks) is not ported. Until it is, Rust owns only verification places.
//!
//! - its data was written by a newer version in a format this one cannot read, or it has workspace
//!   backups (`.backups`), whose pending restore at start is not ported.
//!
//! Before Rust opens anything it takes the directory's lease (`data-dir-lease-rs`, the protocol of
//! `electron/data-dir-lease.mjs`), holds it while it runs and releases it as it stops, so an original
//! started on the same directory is refused, and Rust is refused where an original runs. A lease
//! taken for a directory Rust then leaves to the original is released before the original starts.
//!
//! Once the directory is Rust's to open, it does what the original does before it loads anything
//! (`server/index.ts`): makes the folders a server writes into, records that this version ran
//! (`data-format.json`), and runs the doctor of a version's first start (`doctor-rs`), whose safe
//! repairs and summary are the original's. Not ported of those first steps: the one-time rename of a
//! legacy data directory, the migration of legacy feature flags, a pending workspace restore.

use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};

use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use data_dir_lease_rs::{AcquireOptions, Lease, Leases};
use openrustbot_server::config::Settings;
use openrustbot_server::turn::App;

use crate::auth::OwnedAuth;
use crate::owner;

/// Any of these set to `original` keeps the original the writer.
const SWITCHES: [&str; 4] = [
    "OPENRUSTBOT_SERVER",
    "OPENMAUSBOT_STORAGE",
    "STORAGE",
    "RUNTIME",
];

struct OwnedState {
    app: Arc<App>,
    auth: Arc<OwnedAuth>,
}

static OWNED: OnceLock<Option<OwnedState>> = OnceLock::new();
/// The front door's listening port, remembered once so URL normalization uses it even when unowned.
static FRONT_PORT: OnceLock<u16> = OnceLock::new();
/// The lease Rust holds on the directory it owns.
static LEASE: OnceLock<Lease> = OnceLock::new();
/// What the doctor found as this server started, for the health report (`doctorSummary()`).
static DOCTOR: OnceLock<Option<doctor_rs::DoctorSummary>> = OnceLock::new();

/// The version whose behavior this server has (ADR-002, Profile A).
pub(crate) const VERSION: &str = "0.1.177";

/// `doctorSummary()`: counts and check names of the doctor's run for this version, when Rust owns the
/// data directory and the doctor could run.
pub fn doctor_summary() -> Option<&'static doctor_rs::DoctorSummary> {
    DOCTOR.get().and_then(Option::as_ref)
}

/// The Rust store, when Rust owns the data directory.
pub fn app() -> Option<&'static Arc<App>> {
    OWNED.get().and_then(Option::as_ref).map(|state| &state.app)
}

/// The Rust auth/session state, when Rust owns the data directory.
pub fn auth() -> Option<&'static Arc<OwnedAuth>> {
    OWNED
        .get()
        .and_then(Option::as_ref)
        .map(|state| &state.auth)
}

/// The front door's configured port (default 8080 if queried before startup).
pub fn front_port() -> u16 {
    FRONT_PORT.get().copied().unwrap_or(8080)
}

/// Decides who writes `data_dir`, once, before the original is started. `true`: Rust does, and the
/// original must be given another directory.
pub fn claim(data_dir: &Path, port: u16) -> bool {
    let _ = FRONT_PORT.set(port);
    OWNED
        .get_or_init(|| match open(data_dir, port) {
            Ok(state) => Some(state),
            Err(reason) => {
                eprintln!("front door: the original owns the data directory: {reason}");
                None
            }
        })
        .is_some()
}

fn open(data_dir: &Path, port: u16) -> Result<OwnedState, String> {
    if let Some(switch) = SWITCHES.iter().find(|switch| {
        std::env::var(format!("RUST_ANYTHING_UNIT_{switch}")).is_ok_and(|value| value == "original")
    }) {
        return Err(format!("RUST_ANYTHING_UNIT_{switch}=original"));
    }
    let personal = owner::personal_place(
        |name| std::env::var(name).ok(),
        std::env::vars_os().filter_map(|(name, _)| name.into_string().ok()),
    ) && !owner::marked_cloud_home(data_dir)
        && !std::env::var_os("HOME").is_some_and(|home| owner::marked_cloud_home(Path::new(&home)));
    if !personal {
        return Err("this is not a personal self-hosted place".to_owned());
    }
    let directory = data_dir
        .to_str()
        .ok_or("its path is not text this program can name in a lease")?;
    // `dataFormatAtStart("check")`: before anything in the folder is created, migrated or locked. The
    // original, given the directory, refuses in its own words.
    doctor_rs::check_data_format(directory, VERSION)?;
    // The lease next: nothing else in the directory is read for a decision or written before it is held.
    let lease = Leases::system()
        .acquire(directory, &AcquireOptions::default())
        .map_err(|refusal| refusal.to_string())?;
    match open_held(data_dir, port) {
        Ok(state) => {
            let _ = LEASE.set(lease);
            Ok(state)
        }
        Err(reason) => {
            // The original is about to be started on this directory and takes the lease itself.
            lease.release().map_err(|error| {
                format!("{reason}; and the lease taken for it could not be released: {error}")
            })?;
            Err(reason)
        }
    }
}

/// What is decided and opened under the lease.
fn open_held(data_dir: &Path, port: u16) -> Result<OwnedState, String> {
    if has_rooms(data_dir)? {
        return Err("it holds rooms, which the Rust store does not keep yet".to_owned());
    }
    if openrustbot_server::calendar_calls::holds_room_calls(data_dir)? {
        return Err(
            "it holds scheduled calls with two or more bots, which open rooms the Rust store does not keep yet"
                .to_owned(),
        );
    }
    let env = isolated_environment(data_dir)?;
    let mut settings = Settings::load(data_dir, &env)?;
    // Mirror `rust/launch-isolated-server.sh:99` without injecting harness env vars into
    // `ClaudeInstance.env` (DECISIONS.md): default announcements disabled in isolated runs unless
    // explicitly overridden via `OMB_DISABLE_ANNOUNCEMENTS`.
    settings.announcements_disabled =
        std::env::var("OMB_DISABLE_ANNOUNCEMENTS").map_or(true, |v| v == "1");
    if let Some(unported) = &settings.unported {
        return Err(unported.clone());
    }
    let backups_dir = data_dir.join(".backups");
    if let Ok(meta) = std::fs::symlink_metadata(&backups_dir)
        && (meta.file_type().is_symlink()
            || !meta.is_dir()
            || backups_dir.join("pending-restore.json").exists()
            || backups_dir.join("restore-journal.json").exists())
    {
        return Err(
            "it has workspace backups, whose pending restore at start is not ported".to_owned(),
        );
    }
    at_first_start(data_dir)?;
    let environment_id = auth_rs::load_environment_id(data_dir)?;
    let owned_auth = OwnedAuth::open(data_dir, port, environment_id, &settings)?;
    println!(
        "local requests: {} trust ({})",
        owned_auth.loopback.trust.as_str(),
        owned_auth.loopback.reason
    );
    if let Some(warning) = &owned_auth.loopback.warning {
        eprintln!("local requests: {warning}");
    }
    let exe = std::env::current_exe().ok();
    let hook_helper = exe.as_ref().map(|p| (p.clone(), "omb-hook".to_owned()));
    let permission_proxy = exe.map(|p| (p, "omb-permission-proxy".to_owned()));
    match App::open_with_port(settings, port, hook_helper, permission_proxy) {
        Ok(app) => {
            let hub = app.hub.clone();
            let _ = owned_auth.on_session_revoked(Box::new(move |session_id| {
                hub.close_session(session_id);
            }));
            let auth = Arc::new(owned_auth);
            let auth_for_recording = Arc::clone(&auth);
            app.set_admin_activity_recording(Arc::new(move || {
                auth_for_recording.has_chat_only_access()
            }));
            Ok(OwnedState { app, auth })
        }
        Err(error) => {
            owned_auth.close();
            Err(error)
        }
    }
}

/// What the original does to a directory that is its own before it loads the registries or the
/// messages: `ensureDirs()`, `dataFormatAtStart("stamp")`, `doctorAtStart()`.
fn at_first_start(data_dir: &Path) -> Result<(), String> {
    let directory = data_dir.to_str().ok_or("its path is not text")?;
    for folder in doctor_rs::SERVER_FOLDERS {
        std::fs::create_dir_all(data_dir.join(folder))
            .map_err(|error| format!("its {folder} folder could not be made: {error}"))?;
    }
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |since| since.as_millis() as f64)
    };
    doctor_rs::stamp_data_format(directory, VERSION, now())?;
    let options = doctor_rs::RunOptions::new(directory, VERSION, doctor_rs::Mode::Start, true);
    // The doctor never stops the server: what it could not do is in its lines.
    let summary = doctor_rs::doctor_at_start(options, &mut |line| println!("{line}"));
    let _ = DOCTOR.set(summary);
    Ok(())
}

/// Starts background tasks owned by the Rust server (`memoryUpkeep.start()`,
/// `cleanupStaleAttachmentPartials()`, `server/index.ts:15159`, `server/host/start-upkeep.ts:38`),
/// called once the server is ready to listen so timers align with the original's listen callback.
pub fn start_background() {
    if let Some(app) = app() {
        let _ = app.attachments().cleanup_stale_partials(None);
        if !app.is_move_frozen() {
            app.start_memory_upkeep();
        }
        app.start_calendar_calls();
    }
}

/// Checks the move-freeze front-of-table guard (`server/routes/move-freeze.ts:30-33, 71-72`) for
/// front-door routes outside `openrustbot_server` (`storage`, `stop-line`, fallback `proxy`).
pub fn check_move_freeze_response(
    auth: &auth_rs::RequestAuth,
    method: &str,
    path: &str,
    set_cookie: Option<&str>,
) -> Option<Response> {
    let app = app()?;
    if !app.is_move_frozen() {
        return None;
    }
    let build_json = |status: StatusCode, body: String| {
        let chunks = futures_util::stream::once(async move {
            Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(body))
        });
        let mut builder = Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(cookie) = set_cookie
            && let Ok(value) = axum::http::HeaderValue::from_str(cookie)
        {
            builder = builder.header(header::SET_COOKIE, value);
        }
        builder
            .body(axum::body::Body::from_stream(chunks))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    };
    if let auth_rs::RequestAuth::Loopback {
        companion_device: Some(_),
        ..
    } = auth
        && app.move_freeze_lifts()
        && !(method == "GET" && path == "/api/health")
    {
        let payload = openrustbot_server::routes::move_freeze::companion_moved_payload(
            app.move_freeze_place().as_deref(),
        );
        return Some(build_json(
            StatusCode::GONE,
            openrustbot_server::js::stringify_raw(&payload),
        ));
    }
    if path == "/api/move/freeze" || path == "/api/move/forget" {
        return None;
    }
    let reason = app.move_freeze_refuses(method, path)?;
    Some(build_json(
        StatusCode::CONFLICT,
        openrustbot_server::js::stringify_raw(
            &serde_json::json!({ "error": reason, "code": "moved" }),
        ),
    ))
}

/// Synchronous first phase of graceful shutdown (`server/index.ts:15203-15229`): stops memory
/// upkeep (flushing pending captures) and revokes internal capability bearers while the HTTP
/// server stays listening during teardown.
pub fn stop_cleanup() {
    if let Some(app) = app() {
        app.stop_checkpoints();
        app.stop_memory_upkeep();
        app.revoke_all_internal_capabilities();
    }
}

/// Blocking engine teardown phase of graceful shutdown (`registry.disposeAll()`,
/// `server/index.ts:15231`): closes active and kept CLI engines while the HTTP server stays open.
pub fn stop_engines() {
    if let Some(app) = app() {
        app.close_all();
    }
}

/// Final phase right before process exit (`server/index.ts:15250-15262`): persists the session
/// registry, removes `sessions.json.open`, and releases the data-directory lease. Returns `false`
/// if `sessions.close()` failed (setting `exitCode ||= 1` just like the original).
pub fn finish_shutdown() -> bool {
    let sessions_ok = auth().is_none_or(|auth| auth.close());
    if let Some(lease) = LEASE.get()
        && let Err(error) = lease.release()
    {
        eprintln!("[data-directory] lease release failed: {error}");
    }
    sessions_ok
}

/// Convenience helper running all three shutdown phases sequentially.
#[allow(dead_code)]
pub fn stop() -> bool {
    stop_cleanup();
    stop_engines();
    finish_shutdown()
}

/// `groups.json` with at least one room.
fn has_rooms(data_dir: &Path) -> Result<bool, String> {
    match std::fs::read_to_string(data_dir.join("groups.json")) {
        Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(serde_json::Value::Array(rooms)) => Ok(!rooms.is_empty()),
            Ok(_) | Err(_) => Err("groups.json could not be read".to_owned()),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("groups.json could not be read: {error}")),
    }
}

/// The environment the launcher gives the original, for the engines Rust starts: the launcher
/// prepares the directory (its `config.json`) and prints what it exports.
fn isolated_environment(data_dir: &Path) -> Result<HashMap<String, String>, String> {
    let mut env: HashMap<String, String> = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    let output = Command::new("sh")
        .arg(Path::new(crate::original::ROOT).join("rust/launch-isolated-server.sh"))
        .arg("--prepare")
        .current_dir(crate::original::ROOT)
        .env("OMB_DATA_DIR", data_dir)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| format!("the launcher could not prepare the directory: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "the launcher could not prepare the directory ({})",
            output.status
        ));
    }
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some((name, value)) = line.split_once('=') {
            env.insert(name.to_owned(), value.to_owned());
        }
    }
    Ok(env)
}

/// A request on its way to the original that is about a bot or a thread Rust holds: the original's
/// own directory has no such thing, so its answer would be about another place. Refused instead.
pub fn held_by_rust(method: &Method, target: &str) -> Option<Response> {
    let app = app()?;
    let (path, query) = match auth_rs::parse_request_url(Some(target), front_port()) {
        Ok(url) => (
            url.path().to_owned(),
            url.query().unwrap_or_default().to_owned(),
        ),
        Err(_) => {
            let (p, q) = target.split_once('?').unwrap_or((target, ""));
            (p.to_owned(), q.to_owned())
        }
    };
    let named = path
        .split('/')
        .map(str::to_owned)
        .chain(url::form_urlencoded::parse(query.as_bytes()).map(|(_, value)| value.into_owned()))
        .find(|word| word.len() >= 8 && app.knows(word))?;
    Some(not_ported(&format!(
        "{method} {path} about {named}, which the Rust store holds"
    )))
}

/// `501`: asked for, and not ported yet.
pub fn not_ported(reason: &str) -> Response {
    eprintln!("front door: not ported: {reason}");
    let body = serde_json::json!({ "error": format!("not ported yet in OpenRustBot: {reason}") });
    (
        StatusCode::NOT_IMPLEMENTED,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder() -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        let dir = std::env::temp_dir().join(format!("orb-owned-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a folder");
        dir
    }

    #[test]
    fn rooms_keep_the_original_the_owner() {
        let dir = folder();
        assert_eq!(has_rooms(&dir), Ok(false));
        std::fs::write(dir.join("groups.json"), "[]").expect("groups.json");
        assert_eq!(has_rooms(&dir), Ok(false));
        std::fs::write(dir.join("groups.json"), r#"[{"id":"g"}]"#).expect("groups.json");
        assert_eq!(has_rooms(&dir), Ok(true));
        std::fs::write(dir.join("groups.json"), "{").expect("groups.json");
        assert!(has_rooms(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
