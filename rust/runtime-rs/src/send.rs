//! Port of `server/send-idempotency.ts` (F07, F13).

use futures_util::FutureExt;
use serde_json::{Value, json};
use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::watch;

/// An error every coalesced caller receives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedError {
    pub status: Option<u16>,
    pub message: String,
    pub code: Option<String>,
}

impl SharedError {
    pub fn new(status: Option<u16>, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            code: None,
        }
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }
}

impl std::fmt::Display for SharedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for SharedError {}

fn is_send_id(value: &str) -> bool {
    (16..=80).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `None` is a missing field; JSON `null` is malformed, as in the original.
pub fn parse_send_id(value: Option<&Value>) -> Result<Option<String>, SharedError> {
    match value {
        None => Ok(None),
        Some(Value::String(id)) if is_send_id(id) => Ok(Some(id.clone())),
        Some(_) => Err(SharedError::new(
            Some(400),
            "sendId must be a client-generated id",
        )),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum StopId {
    Missing,
    Malformed,
    Id(String),
}

pub fn parse_stop_id(value: Option<&Value>) -> StopId {
    match parse_send_id(value) {
        Ok(None) => StopId::Missing,
        Ok(Some(id)) => StopId::Id(id),
        Err(_) => StopId::Malformed,
    }
}

#[derive(Debug, PartialEq)]
pub enum AcceptedSend<'a> {
    None,
    Match(&'a Value),
    Conflict,
}

/// Messages are wire JSON: a missing `replyToId` differs from a `null` one.
pub fn accepted_send_match<'a>(
    messages: &'a [Value],
    send_id: &str,
    text: &str,
    reply_to_id: Option<&str>,
    channel_mode: Option<&str>,
) -> AcceptedSend<'a> {
    let is = |v: Option<&Value>, s: &str| v.and_then(Value::as_str) == Some(s);
    let Some(message) = messages.iter().find(|m| is(m.get("sendId"), send_id)) else {
        return AcceptedSend::None;
    };
    let reply_matches = match (message.get("replyToId"), reply_to_id) {
        (None, None) => true,
        (Some(Value::String(a)), Some(b)) => a == b,
        _ => false,
    };
    let mode_matches = match message.get("channelMode") {
        None | Some(Value::Null) => channel_mode.unwrap_or("chat") == "chat",
        mode => is(mode, channel_mode.unwrap_or("chat")),
    };
    if is(message.get("role"), "user")
        && is(message.get("kind"), "text")
        && is(message.get("text"), text)
        && reply_matches
        && mode_matches
    {
        AcceptedSend::Match(message)
    } else {
        AcceptedSend::Conflict
    }
}

pub fn send_fingerprint(
    text: &str,
    reply_to_id: Option<&str>,
    channel_mode: Option<&str>,
) -> String {
    crate::js::stringify(&json!([text, reply_to_id, channel_mode]))
}

type Outcome<T> = Result<T, SharedError>;
type Pending<T> = watch::Receiver<Option<Outcome<T>>>;

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn wait<T: Clone>(mut pending: Pending<T>) -> Outcome<T> {
    match pending.wait_for(Option::is_some).await {
        Ok(value) => value.clone().expect("waited for an outcome"),
        Err(_) => Err(SharedError::new(Some(500), "send was abandoned")),
    }
}

fn panic_message(panic: Box<dyn Any + Send>) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "send panicked".to_owned())
}

/// Runs `work` detached, like a JavaScript promise: a caller that goes away
/// (a closed phone connection) never cancels the send other callers wait on.
fn detach<T, F>(work: F, settled: impl FnOnce(&Outcome<T>) + Send + 'static) -> Pending<T>
where
    T: Clone + Send + Sync + 'static,
    F: Future<Output = Outcome<T>> + Send + 'static,
{
    let (tx, rx) = watch::channel(None);
    tokio::spawn(async move {
        let outcome = AssertUnwindSafe(work)
            .catch_unwind()
            .await
            .unwrap_or_else(|panic| Err(SharedError::new(Some(500), panic_message(panic))));
        settled(&outcome);
        tx.send_replace(Some(outcome));
    });
    rx
}

struct InFlight<T> {
    token: u64,
    fingerprint: String,
    pending: Pending<T>,
}

struct SequencerState<T> {
    next_token: u64,
    entries: HashMap<String, InFlight<T>>,
}

/// Coalesces simultaneous retries of one send onto one operation.
#[derive(Clone)]
pub struct SendSequencer<T> {
    state: Arc<Mutex<SequencerState<T>>>,
}

impl<T> Default for SendSequencer<T> {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(SequencerState {
                next_token: 0,
                entries: HashMap::new(),
            })),
        }
    }
}

impl<T: Clone + Send + Sync + 'static> SendSequencer<T> {
    /// Claims the key now; the returned future only waits for the outcome. A
    /// `work` that is coalesced away or refused is dropped without being polled.
    pub fn run<F>(
        &self,
        key: Option<&str>,
        fingerprint: &str,
        work: F,
    ) -> impl Future<Output = Outcome<T>> + Send + use<T, F>
    where
        F: Future<Output = Outcome<T>> + Send + 'static,
    {
        let pending = self.claim(key.filter(|k| !k.is_empty()), fingerprint, work);
        async move { wait(pending?).await }
    }

    fn claim<F>(
        &self,
        key: Option<&str>,
        fingerprint: &str,
        work: F,
    ) -> Result<Pending<T>, SharedError>
    where
        F: Future<Output = Outcome<T>> + Send + 'static,
    {
        let Some(key) = key else {
            return Ok(detach(work, |_| {}));
        };
        let mut state = lock(&self.state);
        if let Some(existing) = state.entries.get(key) {
            if existing.fingerprint != fingerprint {
                return Err(SharedError::new(
                    Some(409),
                    "sendId already belongs to another message",
                ));
            }
            return Ok(existing.pending.clone());
        }
        state.next_token += 1;
        let token = state.next_token;
        let (shared, owned) = (Arc::clone(&self.state), key.to_owned());
        let pending = detach(work, move |_| {
            let mut state = lock(&shared);
            if state.entries.get(&owned).is_some_and(|e| e.token == token) {
                state.entries.remove(&owned);
            }
        });
        state.entries.insert(
            key.to_owned(),
            InFlight {
                token,
                fingerprint: fingerprint.to_owned(),
                pending: pending.clone(),
            },
        );
        Ok(pending)
    }
}

struct Receipt<T> {
    key: String,
    token: u64,
    at: i64,
    pending: Pending<T>,
}

struct ReceiptState<T> {
    next_token: u64,
    /// Insertion order, oldest first, like a JavaScript `Map`.
    receipts: Vec<Receipt<T>>,
}

/// One answer per Stop: a resent Stop must not stop the turn after it.
pub struct StopReceipts<T> {
    state: Arc<Mutex<ReceiptState<T>>>,
    keep_ms: i64,
    max: usize,
    now: Box<dyn Fn() -> i64 + Send + Sync>,
}

impl<T: Clone + Send + Sync + 'static> StopReceipts<T> {
    pub const KEEP_MS: i64 = 10 * 60_000;
    pub const MAX: usize = 1_000;

    pub fn new(keep_ms: i64, max: usize, now: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        Self {
            state: Arc::new(Mutex::new(ReceiptState {
                next_token: 0,
                receipts: Vec::new(),
            })),
            keep_ms,
            max,
            now: Box::new(now),
        }
    }

    pub fn run<F>(
        &self,
        key: Option<&str>,
        stop: F,
    ) -> impl Future<Output = Outcome<T>> + Send + use<T, F>
    where
        F: Future<Output = Outcome<T>> + Send + 'static,
    {
        wait(self.claim(key.filter(|k| !k.is_empty()), stop))
    }

    fn claim<F>(&self, key: Option<&str>, stop: F) -> Pending<T>
    where
        F: Future<Output = Outcome<T>> + Send + 'static,
    {
        let Some(key) = key else {
            return detach(stop, |_| {});
        };
        let now = (self.now)();
        let mut state = lock(&self.state);
        let expired = state
            .receipts
            .iter()
            .take_while(|r| now - r.at >= self.keep_ms)
            .count();
        state.receipts.drain(..expired);
        if let Some(kept) = state.receipts.iter().find(|r| r.key == key) {
            return kept.pending.clone();
        }
        state.next_token += 1;
        let token = state.next_token;
        let shared = Arc::clone(&self.state);
        let pending = detach(stop, move |outcome: &Outcome<T>| {
            if outcome.is_err() {
                lock(&shared).receipts.retain(|r| r.token != token);
            }
        });
        state.receipts.push(Receipt {
            key: key.to_owned(),
            token,
            at: now,
            pending: pending.clone(),
        });
        if state.receipts.len() > self.max {
            state.receipts.remove(0);
        }
        pending
    }
}
