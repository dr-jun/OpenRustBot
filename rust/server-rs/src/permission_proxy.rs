//! Pure-Rust MCP stdio permission & question proxy subcommand
//! (`launch-isolated-server omb-permission-proxy <socketPath>`), porting
//! `server/permission-proxy.ts` without invoking Node.
//!
//! Stdout is the MCP JSON-RPC channel: never write diagnostic text to stdout.

use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{Mutex, Notify, mpsc, oneshot};

use crate::ask_question::{
    ASK_USER_QUESTION_TOOL, AskQuestion, REFUSED_NEXT_STEP, parse_ask_questions,
    parse_env_allow_question, question_answers_by_question,
};
use crate::js::{Obj, new_id, stringify, stringify_raw};

const UNREACHABLE_QUESTION: &str = "OpenMausBot could not show this question to the person: its question service did not answer. Do not retry this tool. Ask in your reply instead: end it with the exact question and stop there until they answer.";
const UNREACHABLE_PERMISSION: &str = "OpenMausBot could not ask the person to approve this step: its approval service did not answer. Skip this step, and say in your reply what you wanted to do and why, so the person can decide.";
const INVALID_ASK_USER_QUESTION: &str = "OpenMausBot: this AskUserQuestion call had no answerable question (each one needs question text), so nobody was shown it. Ask again with a well-formed call, or continue without it.";
const EXCLUDED_QUESTION_TOOL: &str =
    "OpenMausBot: this question tool is excluded by the bot's tool selection.";
const NO_ANSWER_FALLBACK: &str = "No answer was given — use your best judgment.";
const DENIED_FALLBACK: &str = "Denied from OpenMausBot";
const RETRY_PAUSES_MS: [u64; 3] = [0, 200, 800];

#[derive(Clone, Copy, PartialEq, Eq)]
enum AskKind {
    Question,
    Permission,
}

#[derive(Debug, Clone)]
struct BrokerAnswer {
    behavior: Option<String>,
    message: Option<String>,
    source: Option<String>,
    always: bool,
}

impl BrokerAnswer {
    fn unreachable(kind: AskKind) -> Self {
        Self {
            behavior: Some("deny".to_owned()),
            message: Some(
                match kind {
                    AskKind::Question => UNREACHABLE_QUESTION,
                    AskKind::Permission => UNREACHABLE_PERMISSION,
                }
                .to_owned(),
            ),
            source: Some("system".to_owned()),
            always: false,
        }
    }

    fn from_value(msg: &Value) -> Self {
        let obj = msg.as_object();
        Self {
            behavior: obj
                .and_then(|m| m.get("behavior"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            message: obj
                .and_then(|m| m.get("message"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            source: obj
                .and_then(|m| m.get("source"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            always: obj
                .and_then(|m| m.get("always"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }
    }
}

struct WaitingEntry {
    conn_id: u64,
    kind: AskKind,
    tx: oneshot::Sender<BrokerAnswer>,
}

struct WriteReq {
    line: String,
    result_tx: oneshot::Sender<bool>,
}

#[derive(Clone)]
struct LiveConn {
    id: u64,
    write_tx: mpsc::UnboundedSender<WriteReq>,
}

struct BrokerState {
    live: Option<LiveConn>,
    opening: bool,
    open_done: Arc<Notify>,
    waiting: HashMap<String, WaitingEntry>,
}

struct BrokerClient {
    socket_path: String,
    next_conn_id: AtomicU64,
    state: Mutex<BrokerState>,
}

impl BrokerClient {
    fn new(socket_path: String) -> Arc<Self> {
        Arc::new(Self {
            socket_path,
            next_conn_id: AtomicU64::new(1),
            state: Mutex::new(BrokerState {
                live: None,
                opening: false,
                open_done: Arc::new(Notify::new()),
                waiting: HashMap::new(),
            }),
        })
    }

    async fn open_once(self: &Arc<Self>) -> Option<LiveConn> {
        let stream = UnixStream::connect(&self.socket_path).await.ok()?;
        let conn_id = self.next_conn_id.fetch_add(1, Ordering::Relaxed);
        let (read_half, mut write_half) = stream.into_split();
        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<WriteReq>();
        let conn = LiveConn {
            id: conn_id,
            write_tx,
        };

        // Writer task: writes JSON lines; on write error closes the socket so reader tears down.
        let client_for_writer = Arc::clone(self);
        tokio::spawn(async move {
            while let Some(req) = write_rx.recv().await {
                let ok = write_half.write_all(req.line.as_bytes()).await.is_ok()
                    && write_half.flush().await.is_ok();
                let _ = req.result_tx.send(ok);
                if !ok {
                    let _ = write_half.shutdown().await;
                    client_for_writer.on_conn_closed(conn_id).await;
                    break;
                }
            }
        });

        // Reader task: parses newline-delimited JSON replies from the broker.
        let client_for_reader = Arc::clone(self);
        tokio::spawn(async move {
            let mut reader = BufReader::new(read_half);
            let mut line_buf = Vec::new();
            loop {
                line_buf.clear();
                match reader.read_until(b'\n', &mut line_buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if !line_buf.ends_with(b"\n") {
                            // Node waits for '\n'; partial frame at EOF is ignored before close.
                            break;
                        }
                        line_buf.pop();
                        let line = String::from_utf8_lossy(&line_buf);
                        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                            continue;
                        };
                        if msg.get("t").and_then(Value::as_str) != Some("answer") {
                            continue;
                        }
                        let id = js_string(msg.get("id"));
                        let answer = BrokerAnswer::from_value(&msg);
                        let resolved = {
                            let mut st = client_for_reader.state.lock().await;
                            if st
                                .waiting
                                .get(&id)
                                .is_some_and(|entry| entry.conn_id == conn_id)
                            {
                                st.waiting.remove(&id)
                            } else {
                                None
                            }
                        };
                        if let Some(entry) = resolved {
                            let _ = entry.tx.send(answer);
                        }
                    }
                }
            }
            client_for_reader.on_conn_closed(conn_id).await;
        });

        Some(conn)
    }

    async fn on_conn_closed(&self, conn_id: u64) {
        let stranded: Vec<WaitingEntry> = {
            let mut st = self.state.lock().await;
            if st.live.as_ref().is_some_and(|live| live.id == conn_id) {
                st.live = None;
            }
            let keys: Vec<String> = st
                .waiting
                .iter()
                .filter(|(_, v)| v.conn_id == conn_id)
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter()
                .filter_map(|k| st.waiting.remove(&k))
                .collect()
        };
        for entry in stranded {
            let _ = entry.tx.send(BrokerAnswer::unreachable(entry.kind));
        }
    }

    async fn connection(self: &Arc<Self>) -> Option<LiveConn> {
        loop {
            let notify = {
                let mut st = self.state.lock().await;
                if let Some(live) = &st.live
                    && !live.write_tx.is_closed()
                {
                    return Some(live.clone());
                }
                if !st.opening {
                    st.opening = true;
                    break;
                }
                Arc::clone(&st.open_done)
            };
            notify.notified().await;
        }

        let mut connected = None;
        for pause in RETRY_PAUSES_MS {
            if pause > 0 {
                tokio::time::sleep(Duration::from_millis(pause)).await;
            }
            if let Some(conn) = self.open_once().await {
                connected = Some(conn);
                break;
            }
        }

        let notify = {
            let mut st = self.state.lock().await;
            st.live = connected.clone();
            st.opening = false;
            Arc::clone(&st.open_done)
        };
        notify.notify_waiters();
        connected
    }

    async fn ask(self: &Arc<Self>, ask_id: String, payload: Value, kind: AskKind) -> BrokerAnswer {
        let Some(conn) = self.connection().await else {
            return BrokerAnswer::unreachable(kind);
        };
        let (answer_tx, answer_rx) = oneshot::channel();
        {
            let mut st = self.state.lock().await;
            if !st.live.as_ref().is_some_and(|live| live.id == conn.id) {
                return BrokerAnswer::unreachable(kind);
            }
            st.waiting.insert(
                ask_id.clone(),
                WaitingEntry {
                    conn_id: conn.id,
                    kind,
                    tx: answer_tx,
                },
            );
        }
        let line = format!("{}\n", stringify(&payload));
        let (write_res_tx, write_res_rx) = oneshot::channel();
        if conn
            .write_tx
            .send(WriteReq {
                line,
                result_tx: write_res_tx,
            })
            .is_err()
        {
            let removed = {
                let mut st = self.state.lock().await;
                if st
                    .waiting
                    .get(&ask_id)
                    .is_some_and(|entry| entry.conn_id == conn.id)
                {
                    st.waiting.remove(&ask_id)
                } else {
                    None
                }
            };
            if removed.is_some() {
                return BrokerAnswer::unreachable(kind);
            }
        } else if write_res_rx.await != Ok(true) {
            let removed = {
                let mut st = self.state.lock().await;
                if st
                    .waiting
                    .get(&ask_id)
                    .is_some_and(|entry| entry.conn_id == conn.id)
                {
                    st.waiting.remove(&ask_id)
                } else {
                    None
                }
            };
            if removed.is_some() {
                return BrokerAnswer::unreachable(kind);
            }
        }
        answer_rx
            .await
            .unwrap_or_else(|_| BrokerAnswer::unreachable(kind))
    }
}

fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(Value::Null) => "null".to_owned(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => stringify_raw(other),
    }
}

fn non_empty_str(opt: Option<&str>) -> Option<&str> {
    opt.filter(|s| !s.is_empty())
}

fn tools_list_value(allow_question: bool) -> Value {
    let mut tools = vec![json!({
        "name": "approve",
        "description": "Ask the OpenMausBot user whether a tool use is allowed",
        "inputSchema": {
            "type": "object",
            "properties": {
                "tool_name": { "type": "string" },
                "input": { "type": "object" },
                "tool_use_id": { "type": "string" }
            },
            "required": ["tool_name", "input"]
        }
    })];
    if allow_question {
        tools.push(json!({
            "name": "ask_user",
            "description": "Ask the human who owns this bot a question and wait for their answer. Use whenever you need a decision, a preference, missing information, or sign-off before doing something consequential — do not guess on things the owner would want to decide. Returns their answer as text.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "question": {
                        "type": "string",
                        "description": "The question, with enough context to answer at a glance"
                    },
                    "choices": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional 2-5 suggested answers, shown as one-tap buttons"
                    },
                    "multiSelect": {
                        "type": "boolean",
                        "description": "Set true when the person may pick more than one of the choices. Their picks come back joined with commas."
                    }
                },
                "required": ["question"]
            }
        }));
    }
    Value::Array(tools)
}

fn multi_select_question(args: &Obj) -> Option<Vec<AskQuestion>> {
    if args.get("multiSelect") != Some(&Value::Bool(true)) {
        return None;
    }
    let options = args
        .get("choices")
        .filter(|v| v.is_array())
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let mut item = Obj::new();
    if let Some(q) = args.get("question") {
        item.insert("question".to_owned(), q.clone());
    }
    item.insert("multiSelect".to_owned(), Value::Bool(true));
    item.insert("options".to_owned(), options);
    parse_ask_questions(&json!({ "questions": [Value::Object(item)] }))
}

fn build_jsonrpc_result(id: Option<&Value>, result: Value) -> Value {
    let mut out = Obj::new();
    out.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
    if let Some(id) = id {
        out.insert("id".to_owned(), id.clone());
    }
    out.insert("result".to_owned(), result);
    Value::Object(out)
}

fn build_tool_reply(id: Option<&Value>, text: &str, is_error: bool) -> Value {
    let mut result = Obj::new();
    result.insert(
        "content".to_owned(),
        json!([{ "type": "text", "text": text }]),
    );
    if is_error {
        result.insert("isError".to_owned(), Value::Bool(true));
    }
    build_jsonrpc_result(id, Value::Object(result))
}

fn send_stdout(lock: &std::sync::Mutex<()>, obj: &Value) {
    let line = format!("{}\n", stringify(obj));
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(line.as_bytes());
    let _ = stdout.flush();
}

async fn answer_native_questions(
    broker: &Arc<BrokerClient>,
    input: Option<&Value>,
    questions: Vec<AskQuestion>,
) -> String {
    let ask_id = new_id();
    let q_values: Vec<Value> = questions.iter().map(AskQuestion::to_value).collect();
    let payload = json!({
        "t": "ask",
        "id": ask_id,
        "kind": "question",
        "tool": ASK_USER_QUESTION_TOOL,
        "input": { "questions": q_values }
    });
    let answer = broker.ask(ask_id, payload, AskKind::Question).await;
    if answer.behavior.as_deref() == Some("deny") {
        return stringify(&json!({
            "behavior": "deny",
            "message": non_empty_str(answer.message.as_deref()).unwrap_or(DENIED_FALLBACK),
        }));
    }
    let answers = match (answer.source.as_deref(), answer.message.as_deref()) {
        (Some("user"), Some(msg)) => question_answers_by_question(msg, &questions),
        _ => Obj::new(),
    };
    let mut updated = input
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    updated.insert("answers".to_owned(), Value::Object(answers));
    stringify(&json!({
        "behavior": "allow",
        "updatedInput": Value::Object(updated),
    }))
}

async fn handle_async_tool_call(
    broker: Arc<BrokerClient>,
    stdout_lock: Arc<std::sync::Mutex<()>>,
    id: Option<Value>,
    name: Option<String>,
    args: Obj,
) {
    if name.as_deref() == Some("approve")
        && args.get("tool_name").and_then(Value::as_str) == Some(ASK_USER_QUESTION_TOOL)
    {
        let input = args.get("input");
        let Some(questions) = input.and_then(parse_ask_questions) else {
            let text = stringify(&json!({
                "behavior": "deny",
                "message": INVALID_ASK_USER_QUESTION,
            }));
            send_stdout(&stdout_lock, &build_tool_reply(id.as_ref(), &text, false));
            return;
        };
        let text = answer_native_questions(&broker, input, questions).await;
        send_stdout(&stdout_lock, &build_tool_reply(id.as_ref(), &text, false));
        return;
    }

    let ask_id = new_id();
    let is_question = name.as_deref() == Some("ask_user");
    let picks_several = if is_question {
        multi_select_question(&args)
    } else {
        None
    };
    let suggestions = args
        .get("permission_suggestions")
        .filter(|v| v.is_array())
        .or_else(|| args.get("suggestions").filter(|v| v.is_array()))
        .cloned();

    let payload = if is_question {
        let mut input = Obj::new();
        if let Some(question) = args.get("question") {
            input.insert("question".to_owned(), question.clone());
        }
        if let Some(choices) = args.get("choices") {
            input.insert("choices".to_owned(), choices.clone());
        }
        if let Some(qs) = &picks_several {
            input.insert(
                "questions".to_owned(),
                Value::Array(qs.iter().map(AskQuestion::to_value).collect()),
            );
        }
        let mut obj = Obj::new();
        obj.insert("t".to_owned(), Value::String("ask".to_owned()));
        obj.insert("id".to_owned(), Value::String(ask_id.clone()));
        obj.insert("kind".to_owned(), Value::String("question".to_owned()));
        obj.insert("tool".to_owned(), Value::String("ask_user".to_owned()));
        obj.insert("input".to_owned(), Value::Object(input));
        Value::Object(obj)
    } else {
        let mut obj = Obj::new();
        obj.insert("t".to_owned(), Value::String("ask".to_owned()));
        obj.insert("id".to_owned(), Value::String(ask_id.clone()));
        if let Some(tool_name) = args.get("tool_name") {
            obj.insert("tool".to_owned(), tool_name.clone());
        }
        if let Some(input) = args.get("input") {
            obj.insert("input".to_owned(), input.clone());
        }
        Value::Object(obj)
    };

    let answer = broker
        .ask(
            ask_id,
            payload,
            if is_question {
                AskKind::Question
            } else {
                AskKind::Permission
            },
        )
        .await;

    let mut text = non_empty_str(answer.message.as_deref())
        .unwrap_or(NO_ANSWER_FALLBACK)
        .to_owned();
    if let Some(qs) = &picks_several
        && answer.source.as_deref() == Some("user")
        && let Some(msg) = answer.message.as_deref()
        && let Some(first) = qs.first()
        && let Some(picked) = question_answers_by_question(msg, qs)
            .get(&first.question)
            .and_then(Value::as_str)
    {
        text = picked.to_owned();
    }
    if !is_question {
        if answer.behavior.as_deref() == Some("allow") {
            let updated_input = args
                .get("input")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| Value::Object(Obj::new()));
            let mut result = Obj::new();
            result.insert("behavior".to_owned(), Value::String("allow".to_owned()));
            result.insert("updatedInput".to_owned(), updated_input);
            if answer.always
                && let Some(perms) = suggestions
            {
                result.insert("updatedPermissions".to_owned(), perms);
            }
            text = stringify(&Value::Object(result));
        } else {
            let base = non_empty_str(answer.message.as_deref()).unwrap_or(DENIED_FALLBACK);
            let suffix = if answer.source.as_deref() == Some("user") {
                REFUSED_NEXT_STEP
            } else {
                ""
            };
            text = stringify(&json!({
                "behavior": "deny",
                "message": format!("{base}{suffix}"),
            }));
        }
    }
    let is_error = is_question && answer.behavior.as_deref() == Some("deny");
    send_stdout(
        &stdout_lock,
        &build_tool_reply(id.as_ref(), &text, is_error),
    );
}

fn dispatch_message(
    msg: Value,
    allow_question: bool,
    broker: &Arc<BrokerClient>,
    stdout_lock: &Arc<std::sync::Mutex<()>>,
) {
    let Some(obj) = msg.as_object() else {
        return;
    };
    let method_val = obj.get("method");
    let method_str = method_val.and_then(Value::as_str);
    let id = obj.get("id").cloned();

    if method_str == Some("initialize") {
        let protocol_version = obj
            .get("params")
            .and_then(Value::as_object)
            .and_then(|p| p.get("protocolVersion"))
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| Value::String("2024-11-05".to_owned()));
        let mut result = Obj::new();
        result.insert("protocolVersion".to_owned(), protocol_version);
        result.insert("capabilities".to_owned(), json!({ "tools": {} }));
        result.insert(
            "serverInfo".to_owned(),
            json!({ "name": "openmausbot-permissions", "version": "1" }),
        );
        send_stdout(
            stdout_lock,
            &build_jsonrpc_result(id.as_ref(), Value::Object(result)),
        );
        return;
    }

    if method_str == Some("tools/list") {
        send_stdout(
            stdout_lock,
            &build_jsonrpc_result(
                id.as_ref(),
                json!({ "tools": tools_list_value(allow_question) }),
            ),
        );
        return;
    }

    if method_str == Some("tools/call") {
        let params = obj.get("params").and_then(Value::as_object);
        let name = params
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let args = params
            .and_then(|p| p.get("arguments"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        if name.as_deref() == Some("ask_user") && !allow_question {
            send_stdout(
                stdout_lock,
                &build_tool_reply(id.as_ref(), EXCLUDED_QUESTION_TOOL, false),
            );
            return;
        }
        if name.as_deref() == Some("approve")
            && args.get("tool_name").and_then(Value::as_str) == Some(ASK_USER_QUESTION_TOOL)
            && args.get("input").and_then(parse_ask_questions).is_none()
        {
            let text = stringify(&json!({
                "behavior": "deny",
                "message": INVALID_ASK_USER_QUESTION,
            }));
            send_stdout(stdout_lock, &build_tool_reply(id.as_ref(), &text, false));
            return;
        }

        let broker = Arc::clone(broker);
        let stdout_lock = Arc::clone(stdout_lock);
        tokio::spawn(handle_async_tool_call(broker, stdout_lock, id, name, args));
        return;
    }

    let method_text = match method_val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => stringify_raw(other),
    };
    if method_text.starts_with("notifications/") {
        return;
    }
    if let Some(id_val) = id
        && !id_val.is_null()
    {
        let method_display = js_string(method_val);
        let mut out = Obj::new();
        out.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
        out.insert("id".to_owned(), id_val);
        out.insert(
            "error".to_owned(),
            json!({ "code": -32601, "message": format!("method not found: {method_display}") }),
        );
        send_stdout(stdout_lock, &Value::Object(out));
    }
}

/// Entry point for `<exe> omb-permission-proxy <socketPath>`.
pub fn run() -> ! {
    let raw_scope = std::env::var("OMB_PERMISSION_TOOL_SCOPE").ok();
    let allow_question = match parse_env_allow_question(raw_scope.as_deref()) {
        Ok(allow) => allow,
        Err(err) => {
            eprintln!("Error: {err}");
            std::process::exit(1);
        }
    };
    let socket_path = std::env::args().nth(2).unwrap_or_default();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("building permission proxy runtime");

    rt.block_on(async move {
        let broker = BrokerClient::new(socket_path);
        let stdout_lock = Arc::new(std::sync::Mutex::new(()));

        // Eagerly connect at start so a lingering process never reaches a newer broker at the same path.
        let eager = Arc::clone(&broker);
        tokio::spawn(async move {
            let _ = eager.connection().await;
        });

        let mut reader = BufReader::new(tokio::io::stdin());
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
                    if crate::js::trim(&line).is_empty() {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    dispatch_message(msg, allow_question, &broker, &stdout_lock);
                }
            }
        }
    });
    std::process::exit(0);
}
