//! The original server (OpenMausBot v0.1.177, `f02fb41`), started on a port of its own, and the
//! proxy that hands it every request Rust does not answer yet. Each proxied request is one fallback.
//!
//! A data directory has one writer (ADR-009). The front door chooses the directory and decides who
//! that is (`crate::owned`, ADR-011):
//!
//! - **Rust owns it**: the Rust store opens it, and the original is given a directory of its own. It
//!   then answers only what has no bearing on the bots, threads and messages Rust holds; a request
//!   about one of those that Rust has not ported is refused, never answered from the other directory.
//! - **The original owns it** (a kill switch, a place Rust does not answer for, a live lease): the
//!   original is told where it is, and a Rust unit reads the same files and never writes them (ADR-008).

use std::ffi::OsString;
use std::io::Write;
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};

pub const ROOT: &str = match option_env!("RUST_ANYTHING_REPO") {
    Some(root) => root,
    None => concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
};
const RUN: &[&str] = &["sh", "rust/launch-isolated-server.sh", "{port}"];
const FALLBACK_LOG: &str = "RUST_ANYTHING_FALLBACK_LOG";
const DATA_DIR: &str = "OMB_DATA_DIR";

static CURRENT: OnceLock<Original> = OnceLock::new();

fn resolve(word: &str, port: u16) -> OsString {
    let word = word.replace("{port}", &port.to_string());
    if word.starts_with('-') {
        return word.into();
    }
    let path = Path::new(ROOT).join(&word);
    let looks_like_path = word.contains('/') || word.contains('\\') || path.is_file();
    if looks_like_path && path.exists() {
        return std::path::absolute(&path).unwrap_or(path).into_os_string();
    }
    word.into()
}

fn log() -> Option<std::fs::File> {
    let path = std::env::var_os(FALLBACK_LOG)?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

/// Tells `rust-anything app replay` this build counts its fallbacks, even when it makes none.
pub fn report_fallbacks() {
    let _ = log();
}

/// The data directory the original writes: the one named by `OMB_DATA_DIR`, or a temporary one that
/// goes away with the front door.
struct DataDir {
    path: PathBuf,
    temporary: bool,
}

impl DataDir {
    fn choose() -> Self {
        if let Some(named) = std::env::var_os(DATA_DIR).filter(|dir| !dir.is_empty()) {
            return Self {
                path: PathBuf::from(named),
                temporary: false,
            };
        }
        let path = openrustbot_server::claude::create_private_temp_dir("omb-front-door-")
            .expect("creating the temporary data directory");
        Self {
            path,
            temporary: true,
        }
    }

    /// A directory of the original's own, for while Rust owns the chosen one.
    fn scratch() -> Self {
        let path = openrustbot_server::claude::create_private_temp_dir("omb-front-door-fallback-")
            .expect("creating the fallback data directory");
        Self {
            path,
            temporary: true,
        }
    }

    fn create(&self) {
        if self.temporary {
            return;
        }
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(&self.path)
            .expect("creating the data directory");
    }
}

impl Drop for DataDir {
    fn drop(&mut self) {
        if self.temporary {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// The original server, started on a free port of its own when a kill switch, unowned data dir,
/// or `OMB_NODE_FALLBACK=1` asks for it. When Rust owns the data directory and no fallback switch
/// is set, `base` and `child` are `None` (standalone 100% pure-Rust mode; 0 Node subprocesses).
#[derive(Clone)]
pub struct Original {
    base: Option<String>,
    client: reqwest::Client,
    child: Arc<Mutex<Option<Child>>>,
    data_dir: Arc<Mutex<Option<DataDir>>>,
    fallback_dir: Arc<Mutex<Option<DataDir>>>,
    data_path: PathBuf,
}

/// Returns `true` when the caller explicitly requested the Node fallback sidecar via
/// `OMB_NODE_FALLBACK=1` or any `RUST_ANYTHING_UNIT_*=original` kill switch.
fn fallback_requested_by_env() -> bool {
    if std::env::var("OMB_NODE_FALLBACK").is_ok_and(|v| v == "1") {
        return true;
    }
    std::env::vars_os().any(|(key, val)| {
        key.to_str()
            .is_some_and(|k| k.starts_with("RUST_ANYTHING_UNIT_"))
            && val == "original"
    })
}

impl Original {
    pub async fn start(front_port: u16) -> Self {
        let data_dir = DataDir::choose();
        data_dir.create();
        let owned = crate::owned::claim(&data_dir.path, front_port);
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("an HTTP client");

        if owned && !fallback_requested_by_env() {
            let original = Original {
                base: None,
                client,
                child: Arc::new(Mutex::new(None)),
                data_path: data_dir.path.clone(),
                data_dir: Arc::new(Mutex::new(Some(data_dir))),
                fallback_dir: Arc::new(Mutex::new(None)),
            };
            eprintln!(
                "front door: Rust owns {} (standalone pure-Rust mode; 0 Node subprocesses)",
                original.data_path.display()
            );
            let _ = CURRENT.set(original.clone());
            return original;
        }

        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map(|a| a.port())
            .expect("a free port");
        let fallback_dir = owned.then(DataDir::scratch);
        if let Some(dir) = &fallback_dir {
            dir.create();
        }
        let original_data = fallback_dir
            .as_ref()
            .map_or(&data_dir.path, |dir| &dir.path)
            .clone();
        let (program, rest) = RUN.split_first().expect("the original's command");
        let mut child = Command::new(resolve(program, port))
            .args(rest.iter().map(|w| resolve(w, port)))
            .args(std::env::args_os().skip(1))
            .current_dir(ROOT)
            .env("PORT", port.to_string())
            .env(DATA_DIR, &original_data)
            .env_remove(FALLBACK_LOG)
            .stdin(Stdio::null())
            .spawn()
            .expect("starting the original");
        let deadline = Instant::now() + Duration::from_secs(180);
        while tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err()
        {
            if let Ok(Some(status)) = child.try_wait() {
                panic!("the original exited ({status}) before listening on port {port}");
            }
            assert!(
                Instant::now() < deadline,
                "the original did not listen on port {port}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let original = Original {
            base: Some(format!("http://127.0.0.1:{port}")),
            client,
            child: Arc::new(Mutex::new(Some(child))),
            data_path: data_dir.path.clone(),
            data_dir: Arc::new(Mutex::new(Some(data_dir))),
            fallback_dir: Arc::new(Mutex::new(fallback_dir)),
        };
        eprintln!(
            "front door: the original answers at http://127.0.0.1:{port} on {}",
            original_data.display()
        );
        if owned {
            eprintln!("front door: Rust owns {}", original.data_path.display());
        }
        let _ = CURRENT.set(original.clone());
        original
    }

    /// Returns `true` when running in 100% standalone pure-Rust mode with no Node fallback child.
    pub fn is_standalone(&self) -> bool {
        self.base.is_none()
    }

    /// The running original, for a unit that hands a request back to it.
    pub fn current() -> Option<&'static Original> {
        CURRENT.get()
    }

    /// The chosen data directory: Rust's own, or the one the original writes and a Rust unit may read.
    pub fn data_dir(&self) -> &Path {
        &self.data_path
    }

    pub fn stop(&self) {
        if let Ok(mut slot) = self.child.lock()
            && let Some(mut child) = slot.take()
        {
            terminate(&mut child);
        }
        if let Ok(mut slot) = self.fallback_dir.lock() {
            slot.take();
        }
        if let Ok(mut slot) = self.data_dir.lock() {
            slot.take();
        }
    }

    /// Sends one request to the original and passes its answer through. One fallback.
    ///
    /// `peer` is who connected to the front door. The original trusts a loopback caller as the owner
    /// and tells a remote one by the address of its connection, which behind this proxy is always the
    /// front door's. A request from another machine is therefore marked `X-Forwarded-For`, which the
    /// original reads as proxied and never as the owner.
    pub async fn answer(
        &self,
        method: Method,
        target: &str,
        headers: &HeaderMap,
        body: Bytes,
        peer: Option<SocketAddr>,
    ) -> Response {
        // What Rust holds is never answered from the original's own directory.
        if let Some(refusal) = crate::owned::held_by_rust(&method, target) {
            return refusal;
        }
        let Some(base) = self.base.as_deref() else {
            let path_only = target.split('?').next().unwrap_or(target);
            let payload = serde_json::json!({
                "error": format!("no route: {} {}", method.as_str(), path_only)
            })
            .to_string();
            let chunks = futures_util::stream::once(async move {
                Ok::<_, std::convert::Infallible>(Bytes::from(payload))
            });
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from_stream(chunks))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        };
        if let Some(mut file) = log() {
            let _ = writeln!(file, "{method} {target}");
        }
        let forward_target = if target.starts_with('/') {
            std::borrow::Cow::Borrowed(target)
        } else {
            std::borrow::Cow::Owned(format!("/{target}"))
        };
        let mut request = self
            .client
            .request(method, format!("{base}{forward_target}"))
            .body(body);
        for (name, value) in headers {
            if name != header::HOST {
                request = request.header(name, value);
            }
        }
        // The original takes its own address from Host (same-origin checks, links it prints).
        if let Some(host) = headers.get(header::HOST) {
            request = request.header(header::HOST, host);
        }
        match peer.map(|peer| peer.ip()) {
            Some(ip) if is_loopback(ip) => {}
            Some(ip) => {
                if let Ok(value) = HeaderValue::from_str(&ip.to_string()) {
                    request = request.header("x-forwarded-for", value);
                }
            }
            // No peer address is no proof of a local caller.
            None => request = request.header("x-forwarded-for", "unknown"),
        }
        match request.send().await {
            Ok(answer) => {
                let mut response = Response::builder().status(answer.status());
                for (name, value) in answer.headers() {
                    if name != header::TRANSFER_ENCODING && name != header::CONNECTION {
                        response = response.header(name, value);
                    }
                }
                // Stream upstream responses so Server-Sent Events (`/api/events`) never stall.
                response
                    .body(Body::from_stream(answer.bytes_stream()))
                    .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
            }
            Err(e) => (
                StatusCode::BAD_GATEWAY,
                format!("front door: the original did not answer: {e}"),
            )
                .into_response(),
        }
    }
}

/// `LOOPBACK_PEER` of `server/request-auth.ts`: `127.*`, `::1`, `::ffff:127.*`.
pub fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.octets()[0] == 127,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.octets()[0] == 127,
            None => v6 == std::net::Ipv6Addr::LOCALHOST,
        },
    }
}

/// Who connected, when the server was started with connection info.
pub fn peer_of(parts: &Parts) -> Option<SocketAddr> {
    parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| *peer)
}

/// The original writes its data on SIGTERM (a WAL checkpoint, waiting saves); it is killed only when it
/// does not leave.
fn terminate(child: &mut Child) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .stdin(Stdio::null())
            .status();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Hard upper bound when proxying a request body to the fallback original server (100 MiB file
/// upload limit + 1 MiB headroom). Never `usize::MAX`.
pub const MAX_PROXY_BODY_BYTES: usize = 100 * 1024 * 1024 + 1024 * 1024;

/// Sends the request to the original and passes its answer through. Each call is one fallback.
pub async fn proxy(State(original): State<Original>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let peer = peer_of(&parts);
    if let Some(auth_state) = crate::owned::auth() {
        let raw_target = parts.uri.to_string();
        let url = match auth_rs::parse_request_url(Some(&raw_target), auth_state.port) {
            Ok(url) => url,
            Err(_) => return crate::auth::invalid_url_response(),
        };
        if !crate::auth::is_pre_gate_path(
            &parts.method,
            url.path(),
            auth_state.static_dir.as_deref(),
        ) {
            match auth_state.evaluate_gate_with_url(&parts, peer, &url) {
                crate::auth::GateOutcome::Refused(response) => return response,
                crate::auth::GateOutcome::Allowed {
                    auth: auth @ auth_rs::RequestAuth::Session { .. },
                    reissued_cookie,
                } => {
                    if let Some(refused) = crate::owned::check_move_freeze_response(
                        &auth,
                        parts.method.as_str(),
                        url.path(),
                        reissued_cookie.as_deref(),
                    ) {
                        return refused;
                    }
                    return crate::owned::not_ported(&format!(
                        "{} {} for a paired session (A4b)",
                        parts.method,
                        url.path()
                    ));
                }
                crate::auth::GateOutcome::Allowed {
                    auth: auth @ auth_rs::RequestAuth::Loopback { .. },
                    reissued_cookie,
                } => {
                    if let Some(refused) = crate::owned::check_move_freeze_response(
                        &auth,
                        parts.method.as_str(),
                        url.path(),
                        reissued_cookie.as_deref(),
                    ) {
                        return refused;
                    }
                }
            }
        }
    }
    let target = parts
        .uri
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_string();
    let Ok(body) = axum::body::to_bytes(body, MAX_PROXY_BODY_BYTES).await else {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            "front door: request body exceeds proxy limit",
        )
            .into_response();
    };
    original
        .answer(parts.method, &target, &parts.headers, body, peer)
        .await
}

/// Ctrl-C or SIGTERM: stop taking requests and finish the open ones.
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("a SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_this_machine_is_a_loopback_peer() {
        for local in ["127.0.0.1", "127.8.9.10", "::1", "::ffff:127.0.0.1"] {
            assert!(is_loopback(local.parse().unwrap()), "{local}");
        }
        for remote in [
            "192.168.1.10",
            "10.0.0.1",
            "0.0.0.0",
            "::",
            "fe80::1",
            "::ffff:10.0.0.1",
            "8.8.8.8",
        ] {
            assert!(!is_loopback(remote.parse().unwrap()), "{remote}");
        }
    }
}
