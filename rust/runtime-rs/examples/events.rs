//! `GET /api/events` over real HTTP, plus `POST /emit` so a test can drive it.
//! Not a product server: it has no sign-in. It listens on loopback only.
use axum::{
    Router,
    extract::{Query, State},
    http::HeaderMap,
    response::Response,
    routing::{get, post},
};
use openmausbot_runtime::hub::*;
use std::{collections::HashMap, time::Duration};

async fn events(
    State(hub): State<EventHub>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let options = ClientOptions {
        screens: q.get("screens").map(String::as_str) != Some("off"),
        thread_frames: q.get("frames").map(String::as_str) == Some("thread"),
        ..Default::default()
    };
    let last = last_event_id(&headers);
    response(hub.subscribe(last.as_deref(), q.get("since").map(String::as_str), options))
}

async fn emit(State(hub): State<EventHub>, body: String) -> String {
    let Ok(payload) = serde_json::from_str(&body) else {
        return "bad".into();
    };
    hub.broadcast(Event::shared(payload)).to_string()
}

#[tokio::main]
async fn main() {
    let port: u16 = std::env::var("PORT")
        .expect("PORT")
        .parse()
        .expect("PORT is a number");
    let hub = EventHub::new("rust0001", Duration::from_millis(300));
    let app = Router::new()
        .route("/api/events", get(events))
        .route("/emit", post(emit))
        .with_state(hub);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind");
    axum::serve(listener, app).await.expect("serve");
}
