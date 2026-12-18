//! The webhook receiver's listener (`listenWebhookIngress`, `server/webhook-ingress.ts:181-228`, and
//! its start in `server/index.ts:9380-9398`), when Rust owns the data directory: what it answers is
//! `openrustbot_server::webhooks::ingress`'s.
//!
//! As the original, it listens on `127.0.0.1` at `OMB_WEBHOOK_PORT`, else the app's port + 1, and
//! also on `OMB_WEBHOOK_SOCKET` when that is set, before the app listens. A receiver that cannot
//! listen leaves the app running, and the webhook routes say why (`ingress.error`). When the
//! original owns the directory, its own receiver is the one there is.

use std::net::{Ipv4Addr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use openrustbot_server::js;
use openrustbot_server::webhooks::ingress::{
    self, BodyError, Gate, Headers, IngressStatus, MAX_WEBHOOK_BODY_BYTES, Reply,
};

use crate::owned;

/// The receiver's listeners, while they run.
pub struct Ingress {
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Ingress {
    /// `webhookIngress.server.close()` and its socket's.
    pub fn stop(self) {
        for task in self.tasks {
            task.abort();
        }
    }
}

/// The receiver's port, taken before anything else of this server listens: the original binds it
/// before its app's port, and the original this front door starts beside it is given a free port
/// that must not be this one.
pub struct Reserved {
    listener: Result<tokio::net::TcpListener, String>,
    /// `WEBHOOK_PORT` as the original writes it in its status when the receiver is not there.
    port_text: String,
    advertised: Option<String>,
}

/// `listenWebhookIngress` up to the TCP listen (`server/webhook-ingress.ts:181-207`).
pub async fn reserve(front_port: u16) -> Reserved {
    let env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let port = ingress::webhook_port(env("OMB_WEBHOOK_PORT").as_deref(), front_port);
    let port_text = match &port {
        Ok(port) => port.to_string(),
        Err(number) => number.clone(),
    };
    let advertised =
        match env("OMB_WEBHOOK_PUBLIC_URL").map(|raw| ingress::advertised_webhook_base(&raw)) {
            Some(Err(error)) => {
                return Reserved {
                    listener: Err(error),
                    port_text,
                    advertised: None,
                };
            }
            Some(Ok(base)) => Some(base),
            None => None,
        };
    let listener = match port {
        Err(number) => Err(ingress::bad_port(&number)),
        Ok(port) => tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
            .await
            .map_err(|error| ingress::listen_error(&error, &format!("127.0.0.1:{port}"))),
    };
    Reserved {
        listener,
        port_text,
        advertised,
    }
}

/// Starts the receiver for the place Rust owns; none when the original owns it (its own receiver is
/// the one there is) or the receiver could not listen.
pub fn start(reserved: Reserved) -> Option<Ingress> {
    let app = owned::app()?;
    let Reserved {
        listener,
        port_text,
        advertised,
    } = reserved;
    let unavailable = |error: String| {
        eprintln!("openmausbot webhook receiver unavailable: {error}");
        app.set_webhook_ingress(IngressStatus {
            available: false,
            base_url: format!("http://127.0.0.1:{port_text}"),
            error: Some(error),
        });
        None
    };
    let listener = match listener {
        Ok(listener) => listener,
        Err(error) => return unavailable(error),
    };
    let bound = match listener.local_addr() {
        Ok(address) => address.port(),
        Err(_) => return unavailable("Webhook receiver did not get a TCP address".to_owned()),
    };
    let socket_path = std::env::var("OMB_WEBHOOK_SOCKET")
        .ok()
        .map(|path| js::trim(&path).to_owned())
        .filter(|path| !path.is_empty());
    let router = Router::new().fallback(receive);
    let mut tasks = Vec::new();
    if let Some(path) = &socket_path {
        // A socket left by a server that stopped without closing it would refuse the listen.
        let _ = std::fs::remove_file(path);
        match tokio::net::UnixListener::bind(path) {
            Ok(socket) => {
                let router = router.clone();
                tasks.push(tokio::spawn(async move {
                    let _ = axum::serve(socket, router).await;
                }));
            }
            Err(error) => {
                drop(listener);
                return unavailable(ingress::listen_error(&error, path));
            }
        }
    }
    tasks.push(tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    }));
    let base_url = advertised
        .clone()
        .unwrap_or_else(|| format!("http://127.0.0.1:{bound}"));
    app.set_webhook_ingress(IngressStatus {
        available: true,
        base_url: base_url.clone(),
        error: None,
    });
    println!(
        "openmausbot webhook receiver on http://127.0.0.1:{bound}{}{}",
        socket_path
            .as_ref()
            .map(|path| format!(" and {path}"))
            .unwrap_or_default(),
        if advertised.is_some() {
            format!(" (advertised as {base_url})")
        } else {
            String::new()
        }
    );
    Some(Ingress { tasks })
}

/// `json(res, status, body)`.
fn answer(reply: Reply) -> Response {
    match reply {
        Reply::Json(status, body) => Response::builder()
            .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CACHE_CONTROL, "no-store")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .body(Body::from(js::stringify_raw(&body)))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        Reply::NotPorted(reason) => owned::not_ported(&reason),
    }
}

/// `{ error: "Webhook receiver failed" }`: what the receiver answers when it fails itself.
fn receiver_failed() -> Response {
    answer(Reply::Json(
        500,
        serde_json::json!({ "error": "Webhook receiver failed" }),
    ))
}

/// One request to the receiver: the first look, then the body when it is let in.
async fn receive(request: Request) -> Response {
    let Some(app) = owned::app() else {
        return receiver_failed();
    };
    let (parts, body) = request.into_parts();
    let method = parts.method.as_str().to_owned();
    let target = parts.uri.to_string();
    let pairs: Vec<(String, Vec<u8>)> = parts
        .headers
        .iter()
        .map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().to_vec()))
        .collect();
    let headers = move || {
        Headers::new(
            pairs
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_slice())),
        )
    };
    let first = {
        let headers = headers.clone();
        tokio::task::spawn_blocking(move || ingress::gate(app, &method, &target, &headers())).await
    };
    let (endpoint_id, secret) = match first {
        Ok(Gate::Reply(reply)) => return answer(reply),
        Ok(Gate::Read {
            endpoint_id,
            secret,
        }) => (endpoint_id, secret),
        Err(_) => return receiver_failed(),
    };
    // `readRawBody`: at most `MAX_WEBHOOK_BODY_BYTES`, refused past that.
    let mut stream = body.into_data_stream();
    let mut raw: Vec<u8> = Vec::new();
    let read = loop {
        match stream.next().await {
            None => break Ok(()),
            Some(Ok(chunk)) => {
                if raw.len() + chunk.len() > MAX_WEBHOOK_BODY_BYTES {
                    break Err(BodyError::TooLarge);
                }
                raw.extend_from_slice(&chunk);
            }
            Some(Err(_)) => break Err(BodyError::Unreadable),
        }
    };
    let delivered = tokio::task::spawn_blocking(move || {
        let body = read.map(|()| raw.as_slice());
        ingress::deliver(app, &endpoint_id, &secret, &headers(), body)
    })
    .await;
    match delivered {
        Ok(reply) => answer(reply),
        Err(_) => receiver_failed(),
    }
}
