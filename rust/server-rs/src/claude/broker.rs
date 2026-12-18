//! Unix domain socket permission & question broker (`createPermissionBroker`,
//! `permissionSocketPath`, `brokerSocketCandidates` in `server/drivers/claude.ts:413-592`).
//!
//! One broker is bound per live Claude CLI session (`0o600` socket under `<data_dir>/perm-<tag>.sock`,
//! falling back to `<tmpdir>/omb-perm-<16hex>.sock` on bind/sun_path failure). Stale socket files
//! are unlinked before bind; `pause()` drains pending asks at turn settle while keeping the listener
//! open for the warm CLI; `close()` (and `Drop`) drains pending asks, stops accepting, and unlinks
//! the bound socket.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::{mpsc, oneshot};

use crate::js::{Obj, new_id, now_ms, stringify, stringify_raw};

use super::frames::{CliFrame, FrameAck};

pub const DENY_TIMEOUT_NOTE: &str = "OpenMausBot: nobody answered this permission request in time. Skip this action and finish what you can without it.";
pub const DUPLICATE_ASK_ID_NOTE: &str = "OpenMausBot: duplicate ask id — skipping this request.";
pub const DEFAULT_PERMISSION_TIMEOUT: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskKind {
    Permission,
    Question,
}

impl AskKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskBehavior {
    Allow,
    Deny,
    Answer,
}

impl AskBehavior {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Answer => "answer",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "allow" => Some(Self::Allow),
            "deny" => Some(Self::Deny),
            "answer" => Some(Self::Answer),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskResolutionSource {
    User,
    Timeout,
    System,
}

impl AskResolutionSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Timeout => "timeout",
            Self::System => "system",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BrokerAsk {
    pub id: String,
    pub kind: AskKind,
    pub tool: String,
    pub input: Value,
    pub at: i64,
}

pub fn system_ended_reply(kind: AskKind) -> (AskBehavior, &'static str) {
    match kind {
        AskKind::Question => (
            AskBehavior::Answer,
            "OpenMausBot: the turn is ending — wrap up.",
        ),
        AskKind::Permission => (AskBehavior::Deny, "OpenMausBot: the turn ended"),
    }
}

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// `permissionSocketPath` (`server/drivers/claude.ts:413-420`):
/// `<data_dir>/perm-<prefix><digest>.sock`, where `<prefix>` is the first 4 `[\w-]` chars of
/// `thread_id` and `<digest>` is the first 4 hex chars of `sha256(botId ? "${botId}\0${threadId}" : threadId)`.
pub fn permission_socket_path(data_dir: &Path, thread_id: &str, bot_id: Option<&str>) -> PathBuf {
    let key = match bot_id.filter(|b| !b.is_empty()) {
        Some(bot) => format!("{bot}\0{thread_id}"),
        None => thread_id.to_owned(),
    };
    let prefix: String = thread_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(4)
        .collect();
    let digest = &sha256_hex(&key)[..4];
    data_dir.join(format!("perm-{prefix}{digest}.sock"))
}

/// `brokerSocketCandidates` (`server/drivers/claude.ts:424-438`): primary path under `data_dir`,
/// followed by short temp fallback `<tmpdir>/omb-perm-<16hex>.sock` on POSIX (also falling back to
/// `std::env::temp_dir()` / `/tmp` if a custom `TMPDIR` exceeds macOS's 104-byte `sun_path` limit).
pub fn broker_socket_candidates(
    data_dir: &Path,
    temp_base: &Path,
    thread_id: &str,
    bot_id: Option<&str>,
) -> Vec<PathBuf> {
    let base = permission_socket_path(data_dir, thread_id, bot_id);
    let scope_input = format!(
        "{}\0{}\0{}\0{}",
        data_dir.display(),
        std::process::id(),
        bot_id.unwrap_or(""),
        thread_id
    );
    let scope = &sha256_hex(&scope_input)[..16];
    let file_name = format!("omb-perm-{scope}.sock");
    let mut candidates = vec![base];
    let mut push_unique = |path: PathBuf| {
        if !candidates.contains(&path) {
            candidates.push(path);
        }
    };
    push_unique(temp_base.join(&file_name));
    push_unique(std::env::temp_dir().join(&file_name));
    #[cfg(unix)]
    push_unique(Path::new("/tmp").join(&file_name));
    candidates
}

struct PendingAsk {
    ask: BrokerAsk,
    conn_tx: mpsc::UnboundedSender<String>,
    timeout_abort: Option<tokio::task::AbortHandle>,
}

struct BrokerInner {
    bound_path: PathBuf,
    closed: AtomicBool,
    active: AtomicBool,
    frames_tx: mpsc::UnboundedSender<CliFrame>,
    pending: Mutex<HashMap<String, PendingAsk>>,
    accept_abort: Mutex<Option<tokio::task::AbortHandle>>,
}

pub struct PermissionBroker {
    inner: Arc<BrokerInner>,
}

fn js_id_string(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => new_id(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(other) => stringify_raw(other),
    }
}

fn encode_ended_line(ask_id: &str, kind: AskKind) -> String {
    let (behavior, message) = system_ended_reply(kind);
    format!(
        "{}\n",
        stringify(&json!({
            "t": "answer",
            "id": ask_id,
            "behavior": behavior.as_str(),
            "message": message,
        }))
    )
}

fn encode_answer_line(
    ask_id: &str,
    behavior: AskBehavior,
    message: Option<&str>,
    source: AskResolutionSource,
    always: bool,
) -> String {
    let mut obj = Obj::new();
    obj.insert("t".to_owned(), Value::String("answer".to_owned()));
    obj.insert("id".to_owned(), Value::String(ask_id.to_owned()));
    obj.insert(
        "behavior".to_owned(),
        Value::String(behavior.as_str().to_owned()),
    );
    if let Some(msg) = message {
        obj.insert("message".to_owned(), Value::String(msg.to_owned()));
    }
    obj.insert(
        "source".to_owned(),
        Value::String(source.as_str().to_owned()),
    );
    if always {
        obj.insert("always".to_owned(), Value::Bool(true));
    }
    format!("{}\n", stringify(&Value::Object(obj)))
}

impl BrokerInner {
    fn finish(
        &self,
        ask_id: &str,
        behavior: AskBehavior,
        message: Option<&str>,
        source: AskResolutionSource,
        always: bool,
        ack: Option<oneshot::Sender<()>>,
    ) -> bool {
        let entry = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(ask_id);
        let Some(entry) = entry else {
            return false;
        };
        if let Some(handle) = entry.timeout_abort {
            handle.abort();
        }
        let line = encode_answer_line(ask_id, behavior, message, source, always);
        let _ = entry.conn_tx.send(line);
        let frame_ack = ack.map(FrameAck::new);
        let _ = self.frames_tx.send(CliFrame::RequestResolved {
            ask: entry.ask,
            behavior,
            source,
            ack: frame_ack,
        });
        true
    }

    fn drain(&self) {
        let ids: Vec<(String, AskKind)> = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(id, p)| (id.clone(), p.ask.kind))
            .collect();
        for (id, kind) in ids {
            let (behavior, message) = system_ended_reply(kind);
            self.finish(
                &id,
                behavior,
                Some(message),
                AskResolutionSource::System,
                false,
                None,
            );
        }
    }

    fn close_now(&self) {
        let already_closed = self.closed.swap(true, Ordering::SeqCst);
        self.active.store(false, Ordering::SeqCst);
        self.drain();
        if let Some(handle) = self
            .accept_abort
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            handle.abort();
        }
        if !already_closed {
            let _ = std::fs::remove_file(&self.bound_path);
        }
    }
}

impl PermissionBroker {
    /// Binds the first usable candidate socket (`0o600`), unlinking stale sockets before bind.
    /// Fails closed if no candidate can be bound and restricted to `0o600`.
    pub async fn start(
        candidates: &[PathBuf],
        frames_tx: mpsc::UnboundedSender<CliFrame>,
        timeout: Duration,
    ) -> Result<Arc<Self>, String> {
        let mut bound: Option<(PathBuf, UnixListener)> = None;
        for (index, candidate) in candidates.iter().enumerate() {
            let _ = std::fs::remove_file(candidate);
            let listener = match UnixListener::bind(candidate) {
                Ok(listener) => listener,
                Err(_) => continue,
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if std::fs::set_permissions(candidate, std::fs::Permissions::from_mode(0o600))
                    .is_err()
                {
                    drop(listener);
                    let _ = std::fs::remove_file(candidate);
                    continue;
                }
            }
            if index > 0 {
                eprintln!(
                    "permission broker: {} is still held — bound fallback {}",
                    candidates[0].display(),
                    candidate.display()
                );
            }
            bound = Some((candidate.clone(), listener));
            break;
        }
        let Some((bound_path, listener)) = bound else {
            return Err("claude: permission broker could not bind a local socket".to_owned());
        };

        let inner = Arc::new(BrokerInner {
            bound_path,
            closed: AtomicBool::new(false),
            active: AtomicBool::new(true),
            frames_tx,
            pending: Mutex::new(HashMap::new()),
            accept_abort: Mutex::new(None),
        });

        let accept_inner = Arc::clone(&inner);
        let accept_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let conn_inner = Arc::clone(&accept_inner);
                tokio::spawn(async move {
                    handle_connection(conn_inner, stream, timeout).await;
                });
            }
        });
        *inner
            .accept_abort
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(accept_task.abort_handle());

        Ok(Arc::new(Self { inner }))
    }

    pub fn socket_path(&self) -> &Path {
        &self.inner.bound_path
    }

    /// Marks the broker active again when a warm CLI session starts a subsequent turn.
    pub fn resume(&self) {
        if !self.inner.closed.load(Ordering::SeqCst) {
            self.inner.active.store(true, Ordering::SeqCst);
        }
    }

    /// Answers a pending ask from the user. Returns `Some(ack_rx)` when accepted (signalled once
    /// the turn loop finishes handling `request.resolved`), or `None` when missing or mismatched.
    pub fn answer(
        &self,
        ask_id: &str,
        behavior: AskBehavior,
        message: Option<&str>,
        always: bool,
    ) -> Option<oneshot::Receiver<()>> {
        let kind = {
            let pending = self
                .inner
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            pending.get(ask_id)?.ask.kind
        };
        let mismatched = match kind {
            AskKind::Question => behavior != AskBehavior::Answer,
            AskKind::Permission => behavior == AskBehavior::Answer,
        };
        if mismatched {
            return None;
        }
        let (ack_tx, ack_rx) = oneshot::channel();
        let accepted = self.inner.finish(
            ask_id,
            behavior,
            message,
            AskResolutionSource::User,
            always && behavior == AskBehavior::Allow,
            Some(ack_tx),
        );
        accepted.then_some(ack_rx)
    }

    /// Called at turn settle: marks inactive and drains any pending asks while keeping the socket
    /// listening for the warm CLI's next turn (`server/drivers/claude.ts:577-579, 1403`).
    pub fn pause(&self) {
        self.inner.active.store(false, Ordering::SeqCst);
        self.inner.drain();
    }

    /// Closes the broker, drains pending asks, stops accepting, and unlinks the socket file.
    pub fn close(&self) {
        self.inner.close_now();
    }
}

impl Drop for PermissionBroker {
    fn drop(&mut self) {
        self.inner.close_now();
    }
}

async fn handle_connection(
    inner: Arc<BrokerInner>,
    stream: tokio::net::UnixStream,
    timeout: Duration,
) {
    let (read_half, mut write_half) = stream.into_split();
    let (conn_tx, mut conn_rx) = mpsc::unbounded_channel::<String>();

    tokio::spawn(async move {
        while let Some(line) = conn_rx.recv().await {
            if write_half.write_all(line.as_bytes()).await.is_err()
                || write_half.flush().await.is_err()
            {
                break;
            }
        }
    });

    let mut reader = BufReader::new(read_half);
    let mut line_buf = Vec::new();
    loop {
        line_buf.clear();
        match reader.read_until(b'\n', &mut line_buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if !line_buf.ends_with(b"\n") {
                    break;
                }
                line_buf.pop();
                let line = String::from_utf8_lossy(&line_buf);
                let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if msg.get("t").and_then(Value::as_str) != Some("ask") {
                    continue;
                }
                let ask_id = js_id_string(msg.get("id"));
                let kind = if msg.get("kind").and_then(Value::as_str) == Some("question") {
                    AskKind::Question
                } else {
                    AskKind::Permission
                };
                if inner.closed.load(Ordering::SeqCst) || !inner.active.load(Ordering::SeqCst) {
                    let _ = conn_tx.send(encode_ended_line(&ask_id, kind));
                    continue;
                }
                let duplicate = inner
                    .pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .contains_key(&ask_id);
                if duplicate {
                    eprintln!(
                        "permission broker on {}: duplicate ask id {} — denying",
                        inner.bound_path.display(),
                        stringify_raw(&Value::String(ask_id.clone()))
                    );
                    let dup_line = format!(
                        "{}\n",
                        stringify(&json!({
                            "t": "answer",
                            "id": ask_id,
                            "behavior": "deny",
                            "message": DUPLICATE_ASK_ID_NOTE,
                        }))
                    );
                    let _ = conn_tx.send(dup_line);
                    continue;
                }
                let ask = BrokerAsk {
                    id: ask_id.clone(),
                    kind,
                    tool: msg
                        .get("tool")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_owned(),
                    input: msg.get("input").cloned().unwrap_or_else(|| json!({})),
                    at: now_ms(),
                };
                let timeout_abort = if kind == AskKind::Permission {
                    let timer_inner = Arc::clone(&inner);
                    let timer_ask_id = ask_id.clone();
                    let handle = tokio::spawn(async move {
                        tokio::time::sleep(timeout).await;
                        timer_inner.finish(
                            &timer_ask_id,
                            AskBehavior::Deny,
                            Some(DENY_TIMEOUT_NOTE),
                            AskResolutionSource::Timeout,
                            false,
                            None,
                        );
                    });
                    Some(handle.abort_handle())
                } else {
                    None
                };
                {
                    let mut pending = inner.pending.lock().unwrap_or_else(PoisonError::into_inner);
                    if inner.closed.load(Ordering::SeqCst) || !inner.active.load(Ordering::SeqCst) {
                        if let Some(handle) = timeout_abort {
                            handle.abort();
                        }
                        let _ = conn_tx.send(encode_ended_line(&ask_id, kind));
                        continue;
                    }
                    pending.insert(
                        ask_id,
                        PendingAsk {
                            ask: ask.clone(),
                            conn_tx: conn_tx.clone(),
                            timeout_abort,
                        },
                    );
                }
                let _ = inner.frames_tx.send(CliFrame::RequestOpened(ask));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixStream;

    #[test]
    fn permission_socket_path_and_candidates_match_original_format() {
        let data_dir = Path::new("/tmp/omb-data");
        let temp_base = Path::new("/tmp");
        let p = permission_socket_path(data_dir, "t-123456", Some("bot-1"));
        let name = p.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("perm-t-12") && name.ends_with(".sock"));
        assert_eq!(name.len(), "perm-".len() + 8 + ".sock".len());
        let candidates = broker_socket_candidates(data_dir, temp_base, "t-123456", Some("bot-1"));
        assert!(candidates.len() >= 2);
        assert_eq!(candidates[0], p);
        let fb = candidates[1].file_name().unwrap().to_string_lossy();
        assert!(fb.starts_with("omb-perm-") && fb.ends_with(".sock"));
        assert_eq!(fb.len(), "omb-perm-".len() + 16 + ".sock".len());
    }

    #[tokio::test]
    async fn broker_binds_0600_unlinks_stale_handles_duplicate_inactive_and_close() {
        let dir = PathBuf::from("/tmp").join(format!("orb-brk-{}", &new_id()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = permission_socket_path(&dir, "thr-9", Some("bot-9"));
        // Stale file before bind must be unlinked cleanly.
        std::fs::write(&sock, "stale").unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let broker =
            PermissionBroker::start(std::slice::from_ref(&sock), tx, Duration::from_millis(200))
                .await
                .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let stream = UnixStream::connect(&sock).await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut reader = BufReader::new(r);
        let mut line = String::new();

        // 1. Live question ask + duplicate ask id rejected + behavior mismatch rejected + valid answer accepted.
        w.write_all(
            b"{\"t\":\"ask\",\"id\":\"q1\",\"kind\":\"question\",\"tool\":\"ask_user\",\"input\":{\"question\":\"Pick?\"}}\n",
        )
        .await
        .unwrap();
        let opened = rx.recv().await.unwrap();
        assert!(
            matches!(opened, CliFrame::RequestOpened(ref a) if a.id == "q1" && a.kind == AskKind::Question)
        );

        // Duplicate id denied immediately.
        w.write_all(
            b"{\"t\":\"ask\",\"id\":\"q1\",\"kind\":\"question\",\"tool\":\"ask_user\",\"input\":{\"question\":\"Dup?\"}}\n",
        )
        .await
        .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let dup_reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(dup_reply["behavior"], "deny");
        assert_eq!(dup_reply["message"], DUPLICATE_ASK_ID_NOTE);

        // Behavior mismatch (`allow` on question) returns None.
        assert!(
            broker
                .answer("q1", AskBehavior::Allow, Some("yes"), false)
                .is_none()
        );

        // Matching answer resolves and emits RequestResolved.
        let _ack = broker
            .answer("q1", AskBehavior::Answer, Some("Blue"), false)
            .expect("accepted");
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let ans_reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(ans_reply["behavior"], "answer");
        assert_eq!(ans_reply["message"], "Blue");
        assert_eq!(ans_reply["source"], "user");
        let resolved = rx.recv().await.unwrap();
        assert!(matches!(
            resolved,
            CliFrame::RequestResolved {
                ref ask,
                behavior: AskBehavior::Answer,
                source: AskResolutionSource::User,
                ..
            } if ask.id == "q1"
        ));

        // 2. Permission ask times out after 200ms with DENY_TIMEOUT_NOTE.
        w.write_all(
            b"{\"t\":\"ask\",\"id\":\"p1\",\"tool\":\"Bash\",\"input\":{\"command\":\"ls\"}}\n",
        )
        .await
        .unwrap();
        let _ = rx.recv().await.unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let to_reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(to_reply["behavior"], "deny");
        assert_eq!(to_reply["message"], DENY_TIMEOUT_NOTE);
        assert_eq!(to_reply["source"], "timeout");
        let _ = rx.recv().await.unwrap();

        // 3. Pause marks inactive: ask gets systemEndedReply without opening a card.
        broker.pause();
        assert!(sock.exists(), "pause keeps socket for warm CLI");
        w.write_all(
            b"{\"t\":\"ask\",\"id\":\"q-idle\",\"kind\":\"question\",\"tool\":\"ask_user\",\"input\":{\"question\":\"Idle?\"}}\n",
        )
        .await
        .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let idle_reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(idle_reply["behavior"], "answer");
        assert_eq!(
            idle_reply["message"],
            "OpenMausBot: the turn is ending — wrap up."
        );

        // 4. Close unlinks socket file immediately.
        broker.close();
        assert!(!sock.exists(), "close must unlink socket");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn broker_falls_back_to_short_temp_socket_when_primary_exceeds_sun_path() {
        let deep = PathBuf::from("/tmp").join(format!("orb-deep-{}", "x".repeat(95)));
        let candidates =
            broker_socket_candidates(&deep, Path::new("/tmp"), "thr-fb", Some("bot-fb"));
        let (tx, _rx) = mpsc::unbounded_channel();
        let broker = PermissionBroker::start(&candidates, tx, Duration::from_secs(60))
            .await
            .unwrap();
        assert_ne!(broker.socket_path(), candidates[0]);
        assert!(broker.socket_path().exists());
        let bound = broker.socket_path().to_path_buf();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&bound).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        broker.close();
        assert!(!bound.exists());
    }
}
