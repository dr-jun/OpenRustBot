//! The event bus behind `GET /api/events`: `broadcast`, resume and heartbeat.
//!
//! One lock orders sequence numbers, replay and subscription, so a stream that
//! joins during a broadcast gets that frame exactly once.
//!
//! Team Cloud's per-person frame rewriting is not here. A member stream only
//! ever gets the member frame the caller supplied, never the admin one.

use crate::replay::{
    Delivery, FrameForm, ReplayBuffer, ReplayFrame, cursor_seq, deliver, event_frame, takes_frame,
};
use crate::send::lock;
use futures_util::Stream;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

pub const HEARTBEAT: Duration = Duration::from_secs(15);
pub const HEARTBEAT_FRAME: &str = ": keepalive\n\ndata: {\"kind\":\"ping\"}\n\n";
/// Queued bytes past which a stream counts as backpressured.
pub const HIGH_WATER_MARK: usize = 16 * 1024;

/// Live store view supplied by the caller during broadcast or replay (`memberFrameContext`,
/// `server/index.ts:1199-1212`), avoiding lock re-entry on the caller's store mutex.
pub trait FrameLookup {
    fn bots(&self) -> &[Map<String, Value>];
    fn fresh_bot(&mut self, bot_id: &str) -> Option<Map<String, Value>>;
}

/// Per-stream frame filter invoked on live broadcast and replay (`memberFrame` in
/// `server/index.ts:4710-4723`, `frameForMember` in `server/bot-visibility.ts:528-633`).
pub trait FrameFilter: Send {
    fn filter(
        &mut self,
        lookup: &mut dyn FrameLookup,
        stream_id: &str,
        seq: u64,
        payload: &Value,
        default_frame: Option<&Arc<str>>,
    ) -> Option<Arc<str>>;
}

/// What members get instead of the admin payload.
pub enum MemberPayload {
    Same,
    Other(Value),
    Withheld,
}

pub struct Event {
    pub payload: Value,
    pub member: MemberPayload,
    pub person: Option<String>,
    pub form: Option<FrameForm>,
}

impl Event {
    /// The same frame for everybody.
    pub fn shared(payload: Value) -> Self {
        Self {
            payload,
            member: MemberPayload::Same,
            person: None,
            form: None,
        }
    }
}

type Live = Arc<dyn Fn() -> bool + Send + Sync>;

pub struct ClientOptions {
    pub admin: bool,
    pub screens: bool,
    /// Already narrowed: the caller asked for it and may see whole bots.
    pub thread_frames: bool,
    pub person: Option<String>,
    /// Members cannot resume across an audience change.
    pub member_viewer: bool,
    /// Paired session owning this stream; revoking it closes the stream immediately.
    pub session_id: Option<String>,
    /// Optional per-stream visibility/narrowing filter (`memberFrame`).
    pub filter: Option<Box<dyn FrameFilter>>,
    pub live: Live,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            admin: true,
            screens: true,
            thread_frames: false,
            person: None,
            member_viewer: false,
            session_id: None,
            filter: None,
            live: Arc::new(|| true),
        }
    }
}

struct Queue {
    bytes: usize,
    backpressured: bool,
}

struct Client {
    options: ClientOptions,
    tx: mpsc::UnboundedSender<Arc<str>>,
    queue: Arc<Mutex<Queue>>,
}

impl Client {
    fn wants(&self, kind: &str, form: Option<FrameForm>, person: Option<&str>) -> bool {
        (kind != "screen" || self.options.screens)
            && takes_frame(self.options.thread_frames, form)
            && person.is_none_or(|p| self.options.person.as_deref() == Some(p))
    }

    /// Whether the stream can take more, or `None` when its reader is gone.
    fn write(&self, frame: &Arc<str>, queue: &mut Queue) -> Option<bool> {
        self.tx.send(Arc::clone(frame)).ok()?;
        queue.bytes += frame.len();
        Some(queue.bytes < HIGH_WATER_MARK)
    }

    /// Writes that are not subject to dropping: hello, replay and heartbeat.
    fn write_raw(&self, frame: &Arc<str>) -> bool {
        self.write(frame, &mut lock(&self.queue)).is_some()
    }

    fn deliver(&self, kind: &str, frame: &Arc<str>) -> Delivery {
        let mut queue = lock(&self.queue);
        let (mut backpressured, bytes) = (queue.backpressured, queue.bytes);
        let outcome = deliver(&mut backpressured, bytes, kind, || {
            self.write(frame, &mut queue)
        });
        queue.backpressured = backpressured;
        outcome
    }
}

struct State {
    last_seq: u64,
    next_client: u64,
    replay: ReplayBuffer,
    clients: BTreeMap<u64, Client>,
    whole_skipped_at: u64,
    audience_changed_at: u64,
}

struct Inner {
    stream_id: String,
    state: Mutex<State>,
}

#[derive(Clone)]
pub struct EventHub {
    inner: Arc<Inner>,
    heartbeat: Duration,
}

fn broadcast<'a, 'b>(
    stream_id: &str,
    state: &mut State,
    event: Event,
    mut lookup: Option<&'a mut (dyn FrameLookup + 'b)>,
) -> u64 {
    state.last_seq += 1;
    let seq = state.last_seq;
    let kind = event
        .payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let frame: Arc<str> = event_frame(stream_id, seq, &event.payload).into();
    let client_frame: Option<Arc<str>> = match &event.member {
        MemberPayload::Same => Some(Arc::clone(&frame)),
        MemberPayload::Other(payload) => Some(event_frame(stream_id, seq, payload).into()),
        MemberPayload::Withheld => None,
    };
    let mut gone = Vec::new();
    for (id, client) in &mut state.clients {
        if !client.wants(&kind, event.form, event.person.as_deref()) {
            continue;
        }
        let default_frame = if client.options.admin {
            Some(&frame)
        } else {
            client_frame.as_ref()
        };
        // Fail closed: a stream with a visibility filter never receives a frame when the caller
        // did not supply a live bot roster.
        let out = match (client.options.filter.as_deref_mut(), lookup.as_deref_mut()) {
            (Some(filter), Some(lookup)) => {
                filter.filter(lookup, stream_id, seq, &event.payload, default_frame)
            }
            (Some(_), None) => None,
            (None, _) => default_frame.cloned(),
        };
        if let Some(out) = out
            && client.deliver(&kind, &out) == Delivery::Disconnected
        {
            gone.push(*id);
        }
    }
    for id in gone {
        state.clients.remove(&id);
    }
    state.replay.push_with_payload(
        ReplayFrame {
            seq,
            kind,
            frame: Some(frame),
            client_frame,
            has_payload: true,
            person: event.person,
            form: event.form,
        },
        Some(event.payload),
    );
    seq
}

impl EventHub {
    pub fn new(stream_id: impl Into<String>, heartbeat: Duration) -> Self {
        Self::with_replay(stream_id, heartbeat, ReplayBuffer::default())
    }

    pub fn with_replay(
        stream_id: impl Into<String>,
        heartbeat: Duration,
        replay: ReplayBuffer,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                stream_id: stream_id.into(),
                state: Mutex::new(State {
                    last_seq: 0,
                    next_client: 0,
                    replay,
                    clients: BTreeMap::new(),
                    whole_skipped_at: 0,
                    audience_changed_at: 0,
                }),
            }),
            heartbeat,
        }
    }

    pub fn last_seq(&self) -> u64 {
        lock(&self.inner.state).last_seq
    }

    pub fn client_count(&self) -> usize {
        lock(&self.inner.state).clients.len()
    }

    pub fn has_filtered_clients(&self) -> bool {
        lock(&self.inner.state)
            .clients
            .values()
            .any(|client| client.options.filter.is_some())
    }

    /// Broadcasts without a live bot roster; streams carrying a [`FrameFilter`] fail closed and
    /// receive nothing from this call. Use [`Self::broadcast_with`] when filtered streams exist.
    pub fn broadcast(&self, event: Event) -> u64 {
        broadcast(
            &self.inner.stream_id,
            &mut lock(&self.inner.state),
            event,
            None,
        )
    }

    pub fn broadcast_with(&self, event: Event, lookup: &mut dyn FrameLookup) -> u64 {
        broadcast(
            &self.inner.stream_id,
            &mut lock(&self.inner.state),
            event,
            Some(lookup),
        )
    }

    /// What a member may see changed: older cursors must load a snapshot, and open member streams
    /// are closed (`server/index.ts:4579-4585`).
    pub fn audience_changed(&self) {
        let mut state = lock(&self.inner.state);
        state.audience_changed_at = state.last_seq;
        state
            .clients
            .retain(|_, client| !client.options.member_viewer);
    }

    /// Immediately ends every stream owned by `session_id` (`closeSessionStreams`,
    /// `server/index.ts:4619-4625`).
    pub fn close_session(&self, session_id: &str) {
        let mut state = lock(&self.inner.state);
        state
            .clients
            .retain(|_, client| client.options.session_id.as_deref() != Some(session_id));
    }

    /// `createBotFrames().send`: one thread to streams that asked for it, the
    /// whole bot to the rest, and no whole bot at all when nobody takes it.
    /// `wire` runs under the hub's lock and must not call the hub.
    ///
    /// Streams carrying a [`FrameFilter`] fail closed and receive nothing from this call; use
    /// [`Self::send_bot_with`] when filtered streams exist.
    pub fn send_bot(
        &self,
        thread_ids: &[&str],
        changed_thread: Option<&str>,
        extra: &Map<String, Value>,
        wire: impl Fn(Option<&str>) -> Map<String, Value>,
    ) {
        self.send_bot_inner(
            thread_ids,
            changed_thread,
            extra,
            wire,
            |_| MemberPayload::Same,
            None,
        );
    }

    /// Same as [`Self::send_bot`] with per-member default payload narrowing (`memberFramePayload`)
    /// and a caller-supplied filter context for open member streams.
    pub fn send_bot_with(
        &self,
        thread_ids: &[&str],
        changed_thread: Option<&str>,
        extra: &Map<String, Value>,
        wire: impl Fn(Option<&str>) -> Map<String, Value>,
        member_payload: impl Fn(&Value) -> MemberPayload,
        lookup: &mut dyn FrameLookup,
    ) {
        self.send_bot_inner(
            thread_ids,
            changed_thread,
            extra,
            wire,
            member_payload,
            Some(lookup),
        );
    }

    fn send_bot_inner<'a, 'b>(
        &self,
        thread_ids: &[&str],
        changed_thread: Option<&str>,
        extra: &Map<String, Value>,
        wire: impl Fn(Option<&str>) -> Map<String, Value>,
        member_payload: impl Fn(&Value) -> MemberPayload,
        mut lookup: Option<&'a mut (dyn FrameLookup + 'b)>,
    ) {
        let bot = |only: Option<&str>| {
            let mut bot = wire(only);
            for (key, value) in extra {
                bot.insert(key.clone(), value.clone());
            }
            bot
        };
        let mut state = lock(&self.inner.state);
        let id = &self.inner.stream_id;
        let Some(thread) = changed_thread.filter(|t| thread_ids.contains(t)) else {
            let payload = json!({ "kind": "bot", "bot": bot(None) });
            let member = member_payload(&payload);
            broadcast(
                id,
                &mut state,
                Event {
                    payload,
                    member,
                    person: None,
                    form: None,
                },
                lookup,
            );
            return;
        };
        let thread_payload =
            json!({ "kind": "bot", "bot": bot(Some(thread)), "tasksPartial": true });
        let thread_member = member_payload(&thread_payload);
        broadcast(
            id,
            &mut state,
            Event {
                payload: thread_payload,
                member: thread_member,
                person: None,
                form: Some(FrameForm::Thread),
            },
            lookup.as_deref_mut(),
        );
        if state.clients.values().any(|c| !c.options.thread_frames) {
            let whole_payload = json!({ "kind": "bot", "bot": bot(None) });
            let whole_member = member_payload(&whole_payload);
            broadcast(
                id,
                &mut state,
                Event {
                    payload: whole_payload,
                    member: whole_member,
                    person: None,
                    form: Some(FrameForm::Whole),
                },
                lookup,
            );
        } else {
            state.whole_skipped_at = state.last_seq;
        }
    }

    /// The `Last-Event-ID` header wins over the URL's older `since`.
    ///
    /// Without a live bot roster, filtered streams fail closed on cursor resume (`resumed: false`
    /// and no replayed frames); use [`Self::subscribe_with`] for filtered streams.
    pub fn subscribe(
        &self,
        last_event_id: Option<&str>,
        since: Option<&str>,
        options: ClientOptions,
    ) -> EventStream {
        self.subscribe_inner(last_event_id, since, options, None)
    }

    /// Same as [`Self::subscribe`] with a caller-supplied filter context for replay frames.
    pub fn subscribe_with(
        &self,
        last_event_id: Option<&str>,
        since: Option<&str>,
        options: ClientOptions,
        lookup: &mut dyn FrameLookup,
    ) -> EventStream {
        self.subscribe_inner(last_event_id, since, options, Some(lookup))
    }

    fn subscribe_inner(
        &self,
        last_event_id: Option<&str>,
        since: Option<&str>,
        options: ClientOptions,
        mut lookup: Option<&mut dyn FrameLookup>,
    ) -> EventStream {
        let inner = &self.inner;
        let cursor = cursor_seq(&inner.stream_id, last_event_id)
            .or_else(|| cursor_seq(&inner.stream_id, since));
        let (tx, rx) = mpsc::unbounded_channel();
        let queue = Arc::new(Mutex::new(Queue {
            bytes: 0,
            backpressured: false,
        }));
        let mut client = Client {
            options,
            tx,
            queue: Arc::clone(&queue),
        };
        let mut state = lock(&inner.state);
        let resumed_from = cursor.filter(|&since| {
            since <= state.last_seq
                && state.replay.covers(since, state.last_seq)
                && (client.options.thread_frames || state.whole_skipped_at <= since)
                && !(client.options.member_viewer
                    && state.audience_changed_at > 0
                    && since <= state.audience_changed_at)
                && !(client.options.filter.is_some() && lookup.is_none())
        });
        let hello = json!({
            "kind": "hello",
            "cursor": format!("{}:{}", inner.stream_id, state.last_seq),
            "resumed": resumed_from.is_some(),
        });
        client.write_raw(&format!("data: {}\n\n", crate::js::stringify(&hello)).into());
        if let Some(since) = resumed_from {
            for (entry, payload) in state
                .replay
                .iter_with_payload()
                .filter(|(e, _)| e.seq > since)
            {
                if !client.wants(&entry.kind, entry.form, entry.person.as_deref()) {
                    continue;
                }
                let default_frame = if client.options.admin {
                    entry.frame.as_ref()
                } else {
                    entry.client_frame.as_ref()
                };
                // Fail closed: never deliver a replay frame to a filtered stream without both a
                // live bot roster and the raw payload required by the filter.
                let frame = match (
                    client.options.filter.as_deref_mut(),
                    payload,
                    lookup.as_deref_mut(),
                ) {
                    (Some(filter), Some(payload), Some(lookup)) => {
                        filter.filter(lookup, &inner.stream_id, entry.seq, payload, default_frame)
                    }
                    (Some(_), _, _) => None,
                    (None, _, _) => default_frame.cloned(),
                };
                if let Some(frame) = frame {
                    client.write_raw(&frame);
                }
            }
        }
        state.next_client += 1;
        let id = state.next_client;
        state.clients.insert(id, client);
        drop(state);
        let beat = tokio::spawn(heartbeat(Arc::downgrade(inner), id, self.heartbeat));
        EventStream {
            rx,
            queue,
            id,
            hub: Arc::downgrade(inner),
            heartbeat: beat.abort_handle(),
        }
    }
}

async fn heartbeat(hub: Weak<Inner>, id: u64, every: Duration) {
    let frame: Arc<str> = HEARTBEAT_FRAME.into();
    loop {
        tokio::time::sleep(every).await;
        let Some(hub) = hub.upgrade() else { return };
        let Some(live) = lock(&hub.state)
            .clients
            .get(&id)
            .map(|client| Arc::clone(&client.options.live))
        else {
            return;
        };
        // Outside the lock: a session check may itself use the hub.
        let live = live();
        let mut state = lock(&hub.state);
        let alive = live && state.clients.get(&id).is_some_and(|c| c.write_raw(&frame));
        if !alive {
            state.clients.remove(&id);
            return;
        }
    }
}

/// A stream's frames. It ends when the hub lets the client go, and leaves the
/// hub when it is dropped.
pub struct EventStream {
    rx: mpsc::UnboundedReceiver<Arc<str>>,
    queue: Arc<Mutex<Queue>>,
    id: u64,
    hub: Weak<Inner>,
    heartbeat: AbortHandle,
}

impl Stream for EventStream {
    type Item = Arc<str>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Arc<str>>> {
        let polled = self.rx.poll_recv(cx);
        if let Poll::Ready(Some(frame)) = &polled {
            let mut queue = lock(&self.queue);
            queue.bytes -= frame.len();
            if queue.bytes == 0 {
                queue.backpressured = false;
            }
        }
        polled
    }
}

impl Drop for EventStream {
    fn drop(&mut self) {
        self.heartbeat.abort();
        if let Some(hub) = self.hub.upgrade() {
            lock(&hub.state).clients.remove(&self.id);
        }
    }
}

/// `GET /api/events` for axum.
#[cfg(feature = "http")]
pub fn response(stream: EventStream) -> axum::response::Response {
    use axum::body::{Body, Bytes};
    use axum::http::header::{CACHE_CONTROL, CONNECTION, CONTENT_TYPE};
    use axum::response::IntoResponse;
    use futures_util::StreamExt;

    let body = stream
        .map(|frame| Ok::<_, std::convert::Infallible>(Bytes::copy_from_slice(frame.as_bytes())));
    (
        [
            (CONTENT_TYPE, "text/event-stream"),
            (CACHE_CONTROL, "no-cache"),
            (CONNECTION, "keep-alive"),
        ],
        [("x-accel-buffering", "no")],
        Body::from_stream(body),
    )
        .into_response()
}

/// `Last-Event-ID` as Node reads it: repeated headers join with ", ".
#[cfg(feature = "http")]
pub fn last_event_id(headers: &axum::http::HeaderMap) -> Option<String> {
    let values: Vec<_> = headers
        .get_all("last-event-id")
        .iter()
        .map(|value| String::from_utf8_lossy(value.as_bytes()))
        .collect();
    (!values.is_empty()).then(|| values.join(", "))
}
