mod auth;
mod hook_helper;
mod original;
mod owned;
mod owner;
mod units;
mod webhook_ingress;

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::serve::ListenerExt;
use original::shutdown_signal;

/// Exit code used to ask the launcher for a fresh start (`RESTART_EXIT_CODE`, `server/restart.ts:2`).
const RESTART_EXIT_CODE: i32 = 75;
/// Deadline for async shutdown cleanup before exiting (`SHUTDOWN_DEADLINE_MS`,
/// `server/graceful-shutdown.ts:10`).
const SHUTDOWN_DEADLINE_MS: u64 = 8_000;

fn configured_port() -> u16 {
    ["PORT", "OMB_PORT", "OGB_PORT"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().and_then(|p| p.parse().ok()))
        .unwrap_or(8080)
}

pub fn run() {
    if let Some(sub) = std::env::args_os().nth(1) {
        if sub == "omb-hook" {
            hook_helper::run();
        }
        if sub == "omb-permission-proxy" {
            openrustbot_server::permission_proxy::run();
        }
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("building tokio runtime")
        .block_on(serve());
}

async fn serve() {
    // `performance.timeOrigin`: the doctor tells this process's own unfinished saves by it.
    doctor_rs::process_started();
    original::report_fallbacks();
    let port = configured_port();
    // The webhook receiver's port first, so the original started beside this server cannot be
    // given it (`server/index.ts:9380-9392` binds it before the app's).
    let webhook_port = webhook_ingress::reserve(port).await;
    let original = original::Original::start(port).await;
    let restart_requested = Arc::new(AtomicBool::new(false));
    let restart_notify = Arc::new(tokio::sync::Notify::new());
    if let Some(app) = owned::app() {
        let flag = Arc::clone(&restart_requested);
        let notify = Arc::clone(&restart_notify);
        app.set_on_restart(Arc::new(move || {
            flag.store(true, Ordering::SeqCst);
            notify.notify_one();
        }));
    }
    // The webhook receiver listens before the app does.
    let webhook_receiver = webhook_ingress::start(webhook_port);
    owned::start_background();
    let app = units::router().with_state(original.clone());
    // The original listens on loopback (`listenHost`, `server/lan-address.ts`). Its LAN listener
    // (`OMB_LAN=1`) holds each connection to private addresses, a rule that is not ported, so the
    // front door stays on loopback until it is.
    if std::env::var("OMB_LAN").is_ok_and(|lan| lan == "1") {
        eprintln!("front door: OMB_LAN=1 is not ported yet; listening on this machine only");
    }
    let listener = tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
        .await
        .expect("binding the port");
    let listener = listener.tap_io(|tcp| {
        let _ = tcp.set_nodelay(true);
    });
    // Mirror `createGracefulShutdown` (`server/graceful-shutdown.ts`, `server/index.ts:15201-15273`):
    // keep the HTTP listener serving in-memory state while async cleanup runs (engine teardown and
    // fallback original stop, bounded by `SHUTDOWN_DEADLINE_MS`), then persist sessions, release the
    // lease, and exit with `RESTART_EXIT_CODE` when a clean restart was requested (or `1` if session
    // persistence failed, e.g. after `POST /api/move/forget` removed `sessions.json.open`).
    let notify_for_shutdown = Arc::clone(&restart_notify);
    let restart_for_shutdown = Arc::clone(&restart_requested);
    let original_for_shutdown = original.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = shutdown_signal() => {}
            _ = notify_for_shutdown.notified() => {
                // Let the triggering HTTP response (`POST /api/move/forget` 200) flush first.
                tokio::task::yield_now().await;
            }
        }
        if let Some(receiver) = webhook_receiver {
            receiver.stop();
        }
        owned::stop_cleanup();
        let cleanup = tokio::task::spawn_blocking(move || {
            owned::stop_engines();
            original_for_shutdown.stop();
        });
        let _ = tokio::time::timeout(Duration::from_millis(SHUTDOWN_DEADLINE_MS), cleanup).await;
        let sessions_ok = owned::finish_shutdown();
        let exit_code = if sessions_ok { 0 } else { 1 };
        let final_code = if restart_for_shutdown.load(Ordering::SeqCst) && exit_code == 0 {
            RESTART_EXIT_CODE
        } else {
            exit_code
        };
        std::process::exit(final_code);
    });
    // Each request carries the address of who connected: the original's owner rule rests on it.
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .expect("serving");
}
