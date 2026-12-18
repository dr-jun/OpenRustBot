//! The usage trace routes' reading (F32): `server/usage-trace/{service,ledger,build,spans}.ts` and
//! `traceRootId`/`traceToolLook` of `shared/usage-trace.ts`. A trace root is a turn no other turn
//! in the period handed work to; its tree is the turns under it, their AI steps and tool calls,
//! read from the usage ledger and the span lines beside it (`<data>/usage/spans/<YYYY-MM-DD>.jsonl`).
//!
//! The original also builds nodes from the turns its trace recorder holds in memory (turns still
//! running, or ended and not yet booked). Those are turns of its own process; this port's turns
//! leave the ledger short ([`crate::usage_ledger::UNBOOKED`]) and every answer is refused from then
//! on, so before that there are none and [`TraceRead`] has no live turns.
//!
//! Not ported (each refused, never answered some other way):
//! - a ledger this port's turns have left short, and the ledger rows [`crate::usage_ledger`] does
//!   not read;
//! - a row's `startedAt` or `endedAt` only V8's legacy date parser reads;
//! - a title cut through the middle of a character outside the Basic Multilingual Plane (the
//!   original keeps half of it);
//! - a message the title is read from, or a span line, holding a field in a type the original
//!   does not write (a text that is not a string, a time that is not a number);
//! - two recorded AI steps of one turn starting in the same millisecond (the original's sort
//!   takes them in an order of its sort algorithm's own);
//! - a span line `JSON.parse` reads and `serde_json` does not;
//! - a tool reported by an MCP server named like a property every JavaScript object has
//!   (`constructor`, `__proto__`);
//! - a tree spanning more than [`MAX_SPAN_DAYS`] days of span files, or a span file that is a
//!   folder.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::js::{Obj, iso, truthy, utf16_len};
use crate::js_date::{self, Parsed};
use crate::js_text::{number_value, one_spaced, pattern};
use crate::usage_ledger::{self, Lines, Row, order_of};
use crate::webhooks::encode_uri_component;

const DAY_MS: i64 = 86_400_000;
const TITLE_MAX: usize = 140;
/// A child or a resumed turn can land days after the turn it belongs to.
const LINK_SLACK_MS: i64 = 3 * DAY_MS;
/// `PAGE_MAX`.
pub const PAGE_MAX: u32 = 100;
/// Consecutive uses of one kind of tool fold into a group once there are this many.
const GROUP_MIN: usize = 3;
/// The most span files one tree reads here; the original reads every day between its first start
/// and its last end, however many.
pub const MAX_SPAN_DAYS: i64 = 40_000;

/// The properties every JavaScript object inherits: a lookup of one in an object literal finds it.
const INHERITED: &[&str] = &[
    "__proto__",
    "constructor",
    "__defineGetter__",
    "__defineSetter__",
    "hasOwnProperty",
    "__lookupGetter__",
    "__lookupSetter__",
    "isPrototypeOf",
    "propertyIsEnumerable",
    "toString",
    "valueOf",
    "toLocaleString",
];

/// `Math.max(a, b)`: `NaN` wins.
fn js_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.max(b)
    }
}

fn js_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.min(b)
    }
}

/// `typeof value === "number" && Number.isFinite(value)`.
fn finite(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64).filter(|n| n.is_finite())
}

/// `value ?? fallback` for a number field the original writes as a number or not at all.
fn number_or(value: Option<&Value>, fallback: f64) -> f64 {
    value.and_then(Value::as_f64).unwrap_or(fallback)
}

/// A field of a row [`usage_ledger::plain`] has let through as a string, `null` or absent.
fn text<'a>(map: &'a Obj, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str)
}

/// `parseTime(value)`: a time text as milliseconds, none for no text or one that is not a time.
fn parse_time(value: Option<&str>) -> Result<Option<f64>, String> {
    match value {
        None | Some("") => Ok(None),
        Some(text) => match js_date::parse(text) {
            Parsed::Ms(ms) => Ok(Some(ms).filter(|ms| ms.is_finite())),
            Parsed::Invalid => Ok(None),
            Parsed::Unknown => Err(format!(
                "a usage row whose turn time ({text}) only V8's legacy date parser reads"
            )),
        },
    }
}

/// `TraceTokens` in the order its keys were made: `cacheWrite` and `reasoning` after the three
/// counts, in the order a row first had them.
#[derive(Debug, Clone)]
struct Tokens {
    input: f64,
    cached_input: f64,
    output: f64,
    extra: Vec<(&'static str, f64)>,
}

impl Tokens {
    fn add_extra(&mut self, key: &'static str, n: f64) {
        match self.extra.iter_mut().find(|(known, _)| *known == key) {
            Some((_, value)) => *value += n,
            None => self.extra.push((key, n)),
        }
    }

    fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("input".into(), number_value(self.input));
        out.insert("cachedInput".into(), number_value(self.cached_input));
        out.insert("output".into(), number_value(self.output));
        for (key, n) in &self.extra {
            out.insert((*key).into(), number_value(*n));
        }
        Value::Object(out)
    }

    /// `stepWeight(tokens)`.
    fn weight(&self) -> f64 {
        let cache_write = self
            .extra
            .iter()
            .find(|(key, _)| *key == "cacheWrite")
            .map_or(0.0, |(_, n)| *n);
        step_weight(self.input, self.cached_input, cache_write, self.output)
    }
}

fn step_weight(input: f64, cached_input: f64, cache_write: f64, output: f64) -> f64 {
    js_max(0.0, input - cached_input - cache_write)
        + 0.1 * cached_input
        + 1.25 * cache_write
        + 5.0 * output
}

/// `TurnNode`, as a ledger row makes it.
#[derive(Debug, Clone)]
struct Node {
    key: String,
    thread_id: String,
    turn_id: Option<String>,
    bot_id: String,
    bot_name: String,
    model: String,
    driver_kind: String,
    started_at: f64,
    ended_at: f64,
    timed: bool,
    status: String,
    reason: Option<String>,
    cost_usd: Option<f64>,
    cost_source: Option<String>,
    tokens: Tokens,
    usage_status: String,
    context_tokens: Option<f64>,
    context_window: Option<f64>,
    steps: f64,
    tools: f64,
    tool_errors: f64,
    parent: Option<(String, String)>,
    trigger: Obj,
    children: Vec<usize>,
}

fn turn_key(thread_id: &str, turn_id: &str) -> String {
    format!("{thread_id}:{turn_id}")
}

/// `rowStatus(row)`.
fn row_status(row: &Obj) -> String {
    match text(row, "usageStatus") {
        Some(status) if !status.is_empty() => status.to_owned(),
        _ => {
            let input = number_or(row.get("input"), 0.0);
            let output = number_or(row.get("output"), 0.0);
            if input == 0.0 && output == 0.0 {
                "unavailable".to_owned()
            } else if row.get("cachedInput").is_some_and(Value::is_number) {
                "complete".to_owned()
            } else {
                "partial".to_owned()
            }
        }
    }
}

/// `nodeFromRow(row)`.
fn node_from_row(row: &Row) -> Result<Node, String> {
    let value = &row.value;
    let thread_id = text(value, "threadId").unwrap_or("").to_owned();
    let bot_id = text(value, "botId").unwrap_or("").to_owned();
    let turn_id = text(value, "turnId")
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let key = match &turn_id {
        Some(turn_id) => turn_key(&thread_id, turn_id),
        // `row:${usageRowKey(row)}`.
        None => format!(
            "row:{}|{}|{}",
            text(value, "at").unwrap_or(""),
            thread_id,
            bot_id
        ),
    };
    let started = parse_time(text(value, "startedAt"))?;
    let ended = parse_time(text(value, "endedAt"))?;
    let outcome = value.get("outcome").and_then(Value::as_object);
    let mut tokens = Tokens {
        input: number_or(value.get("input"), 0.0),
        cached_input: number_or(value.get("cachedInput"), 0.0),
        output: number_or(value.get("output"), 0.0),
        extra: Vec::new(),
    };
    for key in ["cacheWrite", "reasoning"] {
        if let Some(n) = finite(value.get(key)) {
            tokens.extra.push((key, n));
        }
    }
    let parent = value
        .get("parent")
        .and_then(Value::as_object)
        .map(|parent| {
            (
                text(parent, "threadId").unwrap_or("").to_owned(),
                text(parent, "turnId").unwrap_or("").to_owned(),
            )
        });
    Ok(Node {
        key,
        thread_id,
        turn_id,
        bot_name: usage_ledger::bot_label(value).to_owned(),
        bot_id,
        model: text(value, "model").unwrap_or("").to_owned(),
        driver_kind: text(value, "driverKind").unwrap_or("").to_owned(),
        started_at: started.unwrap_or(row.at),
        ended_at: ended.unwrap_or(row.at),
        timed: started.is_some(),
        status: outcome
            .and_then(|outcome| text(outcome, "status"))
            .unwrap_or("ok")
            .to_owned(),
        reason: outcome
            .and_then(|outcome| text(outcome, "reason"))
            .filter(|reason| !reason.is_empty())
            .map(str::to_owned),
        cost_usd: finite(value.get("costUsd")),
        cost_source: text(value, "costSource")
            .filter(|source| !source.is_empty())
            .map(str::to_owned),
        tokens,
        usage_status: row_status(value),
        context_tokens: finite(value.get("contextTokens")),
        context_window: finite(value.get("contextWindow")),
        steps: number_or(value.get("steps"), 1.0),
        tools: number_or(value.get("tools"), 0.0),
        tool_errors: number_or(value.get("toolErrors"), 0.0),
        parent,
        trigger: row.trigger().clone(),
        children: Vec::new(),
    })
}

/// `mergeRow(into, row)`: a second row of the same turn adds its cost and tokens.
fn merge_row(into: &mut Node, other: &Node) {
    into.cost_usd = match (into.cost_usd, other.cost_usd) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)),
    };
    into.tokens.input += other.tokens.input;
    into.tokens.cached_input += other.tokens.cached_input;
    into.tokens.output += other.tokens.output;
    for (key, n) in &other.tokens.extra {
        into.tokens.add_extra(key, *n);
    }
    into.ended_at = js_max(into.ended_at, other.ended_at);
}

/// The turns of a period, linked: every node, and the roots in the original's order.
struct Forest {
    nodes: Vec<Node>,
    roots: Vec<usize>,
}

/// `linkTurns(rows, [], liveBot)`.
fn link_turns(rows: &[Row]) -> Result<Forest, String> {
    let mut nodes: Vec<Node> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for row in rows {
        let node = node_from_row(row)?;
        match index.get(&node.key) {
            Some(&at) => merge_row(&mut nodes[at], &node),
            None => {
                index.insert(node.key.clone(), nodes.len());
                nodes.push(node);
            }
        }
    }
    let parent_of = |nodes: &[Node], at: usize| -> Option<usize> {
        let (thread_id, turn_id) = nodes[at].parent.as_ref()?;
        index.get(&turn_key(thread_id, turn_id)).copied()
    };
    let loops = |nodes: &[Node], at: usize| -> bool {
        let mut ancestor = parent_of(nodes, at);
        let mut hops = 0;
        while let Some(up) = ancestor {
            if up == at || hops > nodes.len() {
                return true;
            }
            ancestor = parent_of(nodes, up);
            hops += 1;
        }
        false
    };
    let mut roots = Vec::new();
    for at in 0..nodes.len() {
        match parent_of(&nodes, at) {
            Some(parent) if !loops(&nodes, at) => nodes[parent].children.push(at),
            _ => roots.push(at),
        }
    }
    for at in 0..nodes.len() {
        let mut children = std::mem::take(&mut nodes[at].children);
        children.sort_by(|a, b| order_of(nodes[*a].started_at - nodes[*b].started_at));
        nodes[at].children = children;
    }
    Ok(Forest { nodes, roots })
}

impl Forest {
    /// `subtree(root)`: the root and every turn under it, depth first.
    fn subtree(&self, root: usize) -> Vec<usize> {
        let mut out = Vec::new();
        let mut stack = vec![root];
        while let Some(at) = stack.pop() {
            out.push(at);
            stack.extend(self.nodes[at].children.iter().rev());
        }
        out
    }

    /// `roots(from, to, visible)` once the rows are linked: the roots begun in the period, newest
    /// first, each without the turns in conversations the viewer may not see.
    fn roots_between(&mut self, from: f64, to: f64, visible: &dyn Fn(&str) -> bool) -> Vec<usize> {
        let mut found: Vec<usize> = self
            .roots
            .iter()
            .copied()
            .filter(|at| {
                let node = &self.nodes[*at];
                node.started_at >= from && node.started_at <= to && visible(&node.thread_id)
            })
            .collect();
        for root in &found {
            let mut stack = vec![*root];
            while let Some(at) = stack.pop() {
                let children: Vec<usize> = self.nodes[at]
                    .children
                    .iter()
                    .copied()
                    .filter(|child| visible(&self.nodes[*child].thread_id))
                    .collect();
                stack.extend(children.iter().copied());
                self.nodes[at].children = children;
            }
        }
        found.sort_by(|a, b| order_of(self.nodes[*b].started_at - self.nodes[*a].started_at));
        found
    }
}

/// `traceRootId(threadId, turnId)`, or `row~` and the row's key for a turn with no id.
fn root_id_of(node: &Node) -> String {
    match &node.turn_id {
        Some(turn_id) => format!(
            "{}~{}",
            encode_uri_component(&node.thread_id),
            encode_uri_component(turn_id)
        ),
        None => format!("row~{}", encode_uri_component(&node.key[4..])),
    }
}

/// `TraceTotals`.
#[derive(Debug, Clone, Default)]
struct Totals {
    duration_ms: f64,
    cost_usd: Option<f64>,
    tokens: f64,
    input: f64,
    cached_input: f64,
    output: f64,
    steps: f64,
    tools: f64,
    errors: f64,
}

impl Totals {
    /// `addTotals(into, add)`.
    fn add(&mut self, add: &Totals) {
        self.duration_ms += add.duration_ms;
        if let Some(cost) = add.cost_usd {
            self.cost_usd = Some(self.cost_usd.unwrap_or(0.0) + cost);
        }
        self.tokens += add.tokens;
        self.input += add.input;
        self.cached_input += add.cached_input;
        self.output += add.output;
        self.steps += add.steps;
        self.tools += add.tools;
        self.errors += add.errors;
    }

    fn write(&self, out: &mut Map<String, Value>) {
        out.insert("durationMs".into(), number_value(self.duration_ms));
        out.insert(
            "costUsd".into(),
            self.cost_usd.map_or(Value::Null, number_value),
        );
        out.insert("tokens".into(), number_value(self.tokens));
        out.insert("input".into(), number_value(self.input));
        out.insert("cachedInput".into(), number_value(self.cached_input));
        out.insert("output".into(), number_value(self.output));
        out.insert("steps".into(), number_value(self.steps));
        out.insert("tools".into(), number_value(self.tools));
        out.insert("errors".into(), number_value(self.errors));
    }

    fn to_value(&self) -> Value {
        let mut out = Map::new();
        self.write(&mut out);
        Value::Object(out)
    }
}

/// `SOURCES[root.trigger.kind]`: none for a kind it does not name (the key is left out).
fn source_of(trigger: &Obj) -> Option<Value> {
    let kind = text(trigger, "kind").unwrap_or("");
    Some(Value::from(match kind {
        "user" => "person",
        "owner" => "owner",
        "routine" => "routine",
        "bot" => "bot",
        "helper" => "helper",
        // `Object.prototype`, written as an object with no keys.
        "__proto__" => return Some(json!({})),
        // An inherited method: a function, which `JSON.stringify` leaves out.
        _ => return None,
    }))
}

/// `summarizeRoot(root, title, now)`: the summary and its totals.
fn summarize_root(forest: &Forest, root: usize, title: &str) -> (Value, Totals) {
    let nodes: Vec<&Node> = forest
        .subtree(root)
        .into_iter()
        .map(|at| &forest.nodes[at])
        .collect();
    // No node is running: the turns still running are the recorder's, and there are none.
    let end_of = |node: &Node| node.ended_at;
    let started_at = nodes
        .iter()
        .map(|node| node.started_at)
        .fold(f64::INFINITY, js_min);
    let ended_at = nodes
        .iter()
        .map(|node| end_of(node))
        .fold(f64::NEG_INFINITY, js_max);
    let mut totals = Totals::default();
    for node in &nodes {
        if let Some(cost) = node.cost_usd {
            totals.cost_usd = Some(totals.cost_usd.unwrap_or(0.0) + cost);
        }
        totals.input += node.tokens.input;
        totals.cached_input += node.tokens.cached_input;
        totals.output += node.tokens.output;
        totals.steps += node.steps;
        totals.tools += node.tools;
        totals.errors += node.tool_errors + if node.status == "error" { 1.0 } else { 0.0 };
    }
    totals.tokens = totals.input + totals.output;
    let timed: Vec<&&Node> = nodes.iter().filter(|node| node.timed).collect();
    totals.duration_ms = if timed.is_empty() {
        0.0
    } else {
        timed
            .iter()
            .map(|node| end_of(node))
            .fold(f64::NEG_INFINITY, js_max)
            - timed
                .iter()
                .map(|node| node.started_at)
                .fold(f64::INFINITY, js_min)
    };
    let mut statuses: Vec<&str> = Vec::new();
    for node in &nodes {
        if !statuses.contains(&node.usage_status.as_str()) {
            statuses.push(&node.usage_status);
        }
    }
    let usage_status = if statuses.len() == 1 {
        statuses[0]
    } else if statuses.contains(&"unavailable") || statuses.contains(&"partial") {
        "partial"
    } else {
        "complete"
    };
    let mut bots: Vec<(&str, &str)> = Vec::new();
    for node in &nodes {
        if !node.bot_id.is_empty() && !bots.iter().any(|(id, _)| *id == node.bot_id) {
            bots.push((&node.bot_id, &node.bot_name));
        }
    }
    let root_node = &forest.nodes[root];
    let mut out = Map::new();
    out.insert("id".into(), Value::from(root_id_of(root_node)));
    out.insert("title".into(), Value::from(title));
    if let Some(source) = source_of(&root_node.trigger) {
        out.insert("source".into(), source);
    }
    out.insert("startedAt".into(), number_value(started_at));
    out.insert("endedAt".into(), number_value(ended_at));
    out.insert("running".into(), Value::Bool(false));
    out.insert("timed".into(), Value::Bool(root_node.timed));
    out.insert(
        "bots".into(),
        Value::Array(
            bots.iter()
                .map(|(id, name)| json!({ "id": id, "name": name }))
                .collect(),
        ),
    );
    out.insert("usageStatus".into(), Value::from(usage_status));
    totals.write(&mut out);
    (Value::Object(out), totals)
}

/// What the trace routes read beside the ledger: the conversations' messages, for a root's title.
pub trait TraceRead {
    /// `store.messagesFor(threadId)`.
    fn messages(&mut self, thread_id: &str) -> Result<Vec<Obj>, String>;
}

/// `clip(text)`: one line of single spaces, cut to [`TITLE_MAX`] units with an ellipsis.
fn clip(text: &str) -> Result<String, String> {
    let flat = one_spaced(text);
    if utf16_len(&flat) <= TITLE_MAX {
        return Ok(flat);
    }
    let mut units = 0;
    let mut end = 0;
    for (at, c) in flat.char_indices() {
        let next = units + c.len_utf16();
        if next > TITLE_MAX - 1 {
            if units < TITLE_MAX - 1 {
                return Err(
                    "a trace title cut through a character outside the Basic Multilingual Plane"
                        .to_owned(),
                );
            }
            break;
        }
        units = next;
        end = at + c.len_utf8();
    }
    Ok(format!("{}…", &flat[..end]))
}

fn not_a_type(what: &str) -> String {
    format!("a message whose {what} is in a type the original does not write")
}

/// `titleOf(root)`.
fn title_of(node: &Node, read: &mut dyn TraceRead) -> Result<String, String> {
    if text(&node.trigger, "kind") == Some("routine") {
        return Ok(text(&node.trigger, "label")
            .or_else(|| text(&node.trigger, "routineId"))
            .unwrap_or("")
            .to_owned());
    }
    let messages = read.messages(&node.thread_id)?;
    let request: Option<&Value> = match &node.turn_id {
        Some(turn_id) => messages
            .iter()
            .find(|message| {
                message.get("turnId").and_then(Value::as_str) == Some(turn_id)
                    && truthy(message.get("requestMessageId"))
            })
            .and_then(|message| message.get("requestMessageId")),
        None => None,
    };
    let asked = match request {
        Some(request) => {
            let Value::String(request) = request else {
                return Err(not_a_type("requestMessageId"));
            };
            messages
                .iter()
                .find(|message| message.get("id").and_then(Value::as_str) == Some(request))
        }
        None => {
            let mut found = None;
            for message in messages.iter().rev() {
                if message.get("role").and_then(Value::as_str) != Some("user")
                    || message.get("kind").and_then(Value::as_str) != Some("text")
                {
                    continue;
                }
                let at = match message.get("at") {
                    None => continue,
                    Some(Value::Null) => 0.0,
                    Some(Value::Bool(flag)) => f64::from(u8::from(*flag)),
                    Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
                    Some(_) => return Err(not_a_type("time")),
                };
                if at <= node.started_at + 1_000.0 {
                    found = Some(message);
                    break;
                }
            }
            found
        }
    };
    match asked.and_then(|message| message.get("text")) {
        Some(value) if truthy(Some(value)) => match value {
            Value::String(text) => clip(text),
            _ => Err(not_a_type("text")),
        },
        _ => Ok(String::new()),
    }
}

/// `ledgerRows(dataDir, from, to)`: the rows booked between the two, oldest first.
fn ledger_rows(data_dir: &Path, from: i64, to: i64) -> Result<Vec<Row>, String> {
    if usage_ledger::unbooked(data_dir) {
        return Err(usage_ledger::UNBOOKED_REFUSAL.to_owned());
    }
    let mut out = Vec::new();
    for key in usage_ledger::months_between(from, to) {
        let file = data_dir
            .join(usage_ledger::DIR)
            .join(format!("{key}.jsonl"));
        let Some(text) = usage_ledger::read_text(&file)? else {
            continue;
        };
        for row in usage_ledger::parse_rows(&text, Lines::Readline)? {
            if row.at >= from as f64 && row.at <= to as f64 {
                if !usage_ledger::plain(&row.value) {
                    return Err(
                        "a usage row with a field in a type the original does not write".to_owned(),
                    );
                }
                out.push(row);
            }
        }
    }
    Ok(out)
}

/// `roots(from, to, visible)`.
fn roots(
    data_dir: &Path,
    from: i64,
    to: i64,
    visible: &dyn Fn(&str) -> bool,
) -> Result<(Forest, Vec<usize>), String> {
    let rows = ledger_rows(data_dir, from - LINK_SLACK_MS, to + LINK_SLACK_MS)?;
    let mut forest = link_turns(&rows)?;
    let found = forest.roots_between(from as f64, to as f64, visible);
    Ok((forest, found))
}

/// `list(range, page, visible)`: `TraceList`.
pub fn list(
    data_dir: &Path,
    range: usage_ledger::Range,
    offset: usize,
    limit: usize,
    visible: &dyn Fn(&str) -> bool,
    read: &mut dyn TraceRead,
) -> Result<Value, String> {
    let (forest, found) = roots(data_dir, range.from, range.to, visible)?;
    let mut totals = Totals::default();
    let mut summaries = Vec::new();
    for (index, root) in found.iter().enumerate() {
        let in_page = index >= offset && index < offset + limit;
        let title = if in_page {
            title_of(&forest.nodes[*root], read)?
        } else {
            String::new()
        };
        let (summary, root_totals) = summarize_root(&forest, *root, &title);
        totals.add(&root_totals);
        if in_page {
            summaries.push(summary);
        }
    }
    let mut out = Map::new();
    out.insert("from".into(), Value::from(iso(range.from)));
    out.insert("to".into(), Value::from(iso(range.to)));
    out.insert("totals".into(), totals.to_value());
    out.insert("roots".into(), Value::Array(summaries));
    let next = offset + limit;
    if next < found.len() {
        out.insert("next".into(), Value::from(next));
    }
    Ok(Value::Object(out))
}

/// `decodeURIComponent(text)`: none where it throws.
pub fn decode_uri_component(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let hex = bytes.get(at + 1..at + 3)?;
            if !hex.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            let high = (hex[0] as char).to_digit(16)?;
            let low = (hex[1] as char).to_digit(16)?;
            out.push((high * 16 + low) as u8);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The answer of `detail`: the tree, none for no such trace, or the original's own failure.
pub enum Detail {
    Found(Value),
    Missing,
    /// The original throws (a `URIError`): its router answers 500 with the message.
    Throws(String),
}

/// `detail(id, around, visible)`.
pub fn detail(
    data_dir: &Path,
    id: &str,
    around: Option<i64>,
    now: i64,
    visible: &dyn Fn(&str) -> bool,
    read: &mut dyn TraceRead,
) -> Result<Detail, String> {
    // The original reads the ledger first; nothing in that read throws, so a key it cannot
    // decode fails the same way whatever the ledger holds.
    let key = match id.strip_prefix("row~") {
        Some(rest) => decode_uri_component(rest).map(|rest| format!("row:{rest}")),
        None => id
            .split('~')
            .map(decode_uri_component)
            .collect::<Option<Vec<_>>>()
            .map(|parts| parts.join(":")),
    };
    let Some(key) = key else {
        return Ok(Detail::Throws("URI malformed".to_owned()));
    };
    let center = around.unwrap_or(now);
    let (forest, found) = roots(
        data_dir,
        center - LINK_SLACK_MS,
        now.min(center + DAY_MS),
        visible,
    )?;
    let Some(root) = found.iter().copied().find(|root| {
        forest
            .subtree(*root)
            .iter()
            .any(|at| forest.nodes[*at].key == key)
    }) else {
        return Ok(Detail::Missing);
    };
    let nodes = forest.subtree(root);
    let end = nodes
        .iter()
        .map(|at| forest.nodes[*at].ended_at)
        .fold(f64::NEG_INFINITY, js_max);
    let start = nodes
        .iter()
        .map(|at| forest.nodes[*at].started_at)
        .fold(f64::INFINITY, js_min);
    let turns: HashSet<String> = nodes
        .iter()
        .map(|at| &forest.nodes[*at])
        .filter(|node| node.turn_id.is_some())
        .map(|node| node.key.clone())
        .collect();
    let spans = read_spans(data_dir, &days_between(start, end)?, &turns)?;
    let title = title_of(&forest.nodes[root], read)?;
    let (summary, _) = summarize_root(&forest, root, &title);
    let turn = trace_turn(&forest, root, &spans)?;
    Ok(Detail::Found(json!({ "root": summary, "turns": [turn] })))
}

/// `daysBetween(from, to)`: every UTC day from one to the other, inclusive.
fn days_between(from: f64, to: f64) -> Result<Vec<String>, String> {
    let first = (from / DAY_MS as f64).floor() as i64;
    let last = (to / DAY_MS as f64).floor() as i64;
    if last - first > MAX_SPAN_DAYS {
        return Err(format!(
            "a trace whose turns span more than {MAX_SPAN_DAYS} days of span files"
        ));
    }
    Ok((first..=last)
        .map(|day| iso(day * DAY_MS)[..10].to_owned())
        .collect())
}

/// One span line, as the original keeps it: the parsed object.
#[derive(Debug, Clone)]
struct Span(Obj);

impl Span {
    fn str(&self, key: &str) -> &str {
        self.0.get(key).and_then(Value::as_str).unwrap_or("")
    }

    fn started_at(&self) -> f64 {
        self.0
            .get("startedAt")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
    }

    /// `span.endedAt`: `Some(None)` for `null`.
    fn ended_at(&self) -> Option<Option<f64>> {
        match self.0.get("endedAt") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(value) => Some(value.as_f64()),
        }
    }

    fn running(&self) -> bool {
        truthy(self.0.get("running"))
    }
}

/// `isSpan(value)`.
fn is_span(value: &Value) -> bool {
    let Some(span) = value.as_object() else {
        return false;
    };
    matches!(
        span.get("kind").and_then(Value::as_str),
        Some("step" | "tool")
    ) && span.get("id").is_some_and(Value::is_string)
        && span.get("threadId").is_some_and(Value::is_string)
        && span.get("turnId").is_some_and(Value::is_string)
        && span
            .get("startedAt")
            .and_then(Value::as_f64)
            .is_some_and(f64::is_finite)
}

/// `/"threadId":"([^"]*)","turnId":"([^"]*)"/.exec(line)`: the two captures.
fn line_key(line: &str) -> Option<(&str, &str)> {
    const OPEN: &str = "\"threadId\":\"";
    const MIDDLE: &str = "\",\"turnId\":\"";
    let mut from = 0;
    while let Some(found) = line[from..].find(OPEN) {
        let start = from + found + OPEN.len();
        if let Some(close) = line[start..].find('"') {
            let thread_id = &line[start..start + close];
            let after = start + close;
            if line[after..].starts_with(MIDDLE) {
                let turn_start = after + MIDDLE.len();
                if let Some(end) = line[turn_start..].find('"') {
                    return Some((thread_id, &line[turn_start..turn_start + end]));
                }
            }
        }
        from = from + found + 1;
    }
    None
}

/// `readSpans(dataDir, days, turns)`: the spans of those turns, the last line per id winning.
fn read_spans(
    data_dir: &Path,
    days: &[String],
    turns: &HashSet<String>,
) -> Result<HashMap<String, Vec<Span>>, String> {
    let dir = data_dir.join(usage_ledger::DIR).join("spans");
    // Insertion order of the original's map: a later line for an id moves it to the end.
    let mut latest: Vec<(String, Span)> = Vec::new();
    for day in days {
        let file = dir.join(format!("{day}.jsonl"));
        if file.is_dir() {
            return Err("a span file that is a folder".to_owned());
        }
        let Ok(bytes) = std::fs::read(&file) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        for line in usage_ledger::lines(&text, Lines::Readline) {
            if line.is_empty() {
                continue;
            }
            if let Some((thread_id, turn_id)) = line_key(line)
                && !turns.contains(&turn_key(thread_id, turn_id))
            {
                continue;
            }
            let Some(value) = usage_ledger::parse_line(line)? else {
                continue;
            };
            if !is_span(&value) {
                continue;
            }
            let Value::Object(span) = value else {
                continue;
            };
            let span = Span(span);
            if !turns.contains(&turn_key(span.str("threadId"), span.str("turnId"))) {
                continue;
            }
            let id = span.str("id").to_owned();
            latest.retain(|(known, _)| *known != id);
            latest.push((id, span));
        }
    }
    let mut by_turn: HashMap<String, Vec<Span>> = HashMap::new();
    for (_, span) in latest {
        if !matches!(
            span.0.get("endedAt"),
            None | Some(Value::Null | Value::Number(_))
        ) {
            return Err("a span whose end is not a time in milliseconds".to_owned());
        }
        let key = turn_key(span.str("threadId"), span.str("turnId"));
        by_turn.entry(key).or_default().push(span);
    }
    Ok(by_turn)
}

/// One step or tool of a turn, before runs of tools fold into groups.
struct Item {
    step: bool,
    id: String,
    started_at: f64,
    /// `endedAt ?? startedAt`.
    end: f64,
    running: bool,
    /// A tool's error status.
    error: bool,
    icon: String,
    app: Option<String>,
    server: Option<String>,
    name: String,
    value: Map<String, Value>,
}

/// `traceToolLook(name)`: the icon, and the app or MCP server.
fn tool_look(name: &str) -> Result<(String, Option<String>, Option<String>), String> {
    pattern!(mcp_server, r"^mcp__(.+?)__", false);
    pattern!(composio_action, r"^([A-Z][A-Z0-9]+)_[A-Z0-9_]+$", false);
    let server = mcp_server()
        .find(name)
        .and_then(|found| found.get(1))
        .map(str::to_owned);
    if let Some(server) = &server
        && INHERITED.contains(&server.as_str())
    {
        return Err(format!(
            "a tool of an MCP server named {server}, a property every JavaScript object has"
        ));
    }
    let bare = crate::tool_surface::without_namespace(name);
    let composio = composio_action()
        .find(&bare)
        .and_then(|found| found.get(1))
        .map(str::to_owned);
    if let Some(app) = &composio
        && app != "COMPOSIO"
    {
        return Ok(("app".to_owned(), Some(app.to_lowercase()), None));
    }
    let connected = server
        .as_deref()
        .is_some_and(|server| server == "composio" || server == "own_apps");
    if connected || composio.is_some() {
        return Ok(("app".to_owned(), None, None));
    }
    if let Some(surface) = crate::tool_surface::tool_surface_kind(name) {
        return Ok((surface.to_owned(), None, None));
    }
    let lower = bare.to_lowercase();
    for (test, icon) in built_in_icons() {
        if test(&lower) {
            return Ok((icon.to_owned(), None, None));
        }
    }
    if let Some(server) = &server {
        let icon = match server.as_str() {
            "phone" => Some("phone"),
            "data" => Some("data"),
            "dweb" => Some("web"),
            "browser" => Some("browser"),
            "computer" => Some("computer"),
            _ => None,
        };
        if let Some(icon) = icon {
            return Ok((icon.to_owned(), None, None));
        }
        if !matches!(server.as_str(), "agents" | "ogb" | "composio" | "own_apps") {
            return Ok(("mcp".to_owned(), None, Some(server.clone())));
        }
    }
    Ok(("tool".to_owned(), None, None))
}

type IconTest = fn(&str) -> bool;

/// `BUILT_IN_ICONS`, in order.
fn built_in_icons() -> [(IconTest, &'static str); 13] {
    pattern!(
        search,
        r"^(?:websearch|web_search|search_web|google_search|x_search|research)$",
        false
    );
    pattern!(
        web,
        r"^(?:webfetch|web_fetch|fetch|open_url|read_url|fetch_url)$",
        false
    );
    pattern!(
        terminal,
        r"^(?:bash|shell|terminal|run_command|execute|exec|vm_exec|computer_exec|run_shell_command|local_shell|killshell|bashoutput)$",
        false
    );
    pattern!(
        files,
        r"^(?:read|read_file|write|write_file|create_file|edit|multiedit|str_replace|apply_patch|notebookedit|delete|grep|glob|find|ls|list_files|attach_file|view|tool_result_read)$",
        false
    );
    pattern!(
        memory,
        r"^(?:memory|remember|recall|memory_[a-z_]+|search_memory|save_memory|session_search|session_read)$",
        false
    );
    pattern!(
        routine,
        r"^(?:routine|routines|schedule|cron)(?:_[a-z_]+)?$|^[a-z_]*(?:routine|trigger)[a-z_]*$",
        false
    );
    pattern!(
        page,
        r"^(?:publish_app|publish_page|unpublish_page|[a-z_]*page_publish[a-z_]*|pages?_[a-z_]+)$",
        false
    );
    pattern!(
        widget,
        r"^(?:show_html|show_widget|render_widget|show_chart|show_table|show_card|widget|[a-z_]*_card)$",
        false
    );
    pattern!(
        bots,
        r"^(?:coordinate_bots|ask_bots?|delegate|task|agent|assignment_status|send_to_bot|select_computer|create_bot)$",
        false
    );
    pattern!(
        bots_threads,
        r"^(?:(?:open|start|list|close|retry)_threads?|list_bots|list_rooms|list_room_targets|post_to_room|create_room|manage_room)$",
        false
    );
    pattern!(phone, r"^(?:phone|android|adb)(?:_[a-z_]+)?$", false);
    pattern!(plan, r"^(?:todowrite|update_plan|plan|think)$", false);
    pattern!(
        image,
        r"^(?:generate_image|edit_image|image_generation|imagegen|create_image)$",
        false
    );
    [
        (|text| search().test(text), "search"),
        (|text| web().test(text), "web"),
        (|text| terminal().test(text), "terminal"),
        (|text| files().test(text), "files"),
        (|text| memory().test(text), "memory"),
        (|text| routine().test(text), "routine"),
        (|text| page().test(text), "page"),
        (|text| widget().test(text), "widget"),
        (|text| bots().test(text), "bots"),
        (|text| bots_threads().test(text), "bots"),
        (|text| phone().test(text), "phone"),
        (|text| plan().test(text), "plan"),
        (|text| image().test(text), "image"),
    ]
}

/// A number field of a step's recorded `tokens`, as `stepWeight` reads it.
fn token_number(tokens: &Value, key: &str, nullish_zero: bool) -> Result<f64, String> {
    let Some(map) = tokens.as_object() else {
        // A truthy value that is no object has none of the fields.
        return Ok(if nullish_zero { 0.0 } else { f64::NAN });
    };
    match map.get(key) {
        None if nullish_zero => Ok(0.0),
        None => Ok(f64::NAN),
        Some(Value::Null) => Ok(0.0),
        Some(Value::Bool(flag)) => Ok(f64::from(u8::from(*flag))),
        Some(Value::Number(n)) => Ok(n.as_f64().unwrap_or(f64::NAN)),
        Some(_) => Err(format!("a span whose token count {key} is not a number")),
    }
}

/// What a step's weight is read from: its recorded tokens (any truthy value), or the turn's own.
enum StepTokens {
    Recorded(Value),
    Turn(f64),
    None,
}

/// `stepsOf(node, spans)`, each with its share of the turn's cost.
fn steps_of(node: &Node, own: &[Span]) -> Result<Vec<Item>, String> {
    let recorded: Vec<&Span> = own
        .iter()
        .filter(|span| span.str("kind") == "step")
        .collect();
    let mut steps: Vec<Item> = Vec::new();
    let mut tokens_of: Vec<StepTokens> = Vec::new();
    if !recorded.is_empty() {
        for span in &recorded {
            let mut value = Map::new();
            value.insert("kind".into(), Value::from("step"));
            value.insert("id".into(), Value::from(span.str("id")));
            value.insert("startedAt".into(), span.0["startedAt"].clone());
            if let Some(ended) = span.0.get("endedAt") {
                value.insert("endedAt".into(), ended.clone());
            }
            let tokens = span.0.get("tokens").filter(|tokens| truthy(Some(tokens)));
            if let Some(tokens) = tokens {
                value.insert("tokens".into(), tokens.clone());
            }
            for key in ["contextTokens", "contextWindow"] {
                if let Some(raw) = span.0.get(key) {
                    value.insert(key.into(), raw.clone());
                }
            }
            if span.running() {
                value.insert("running".into(), Value::Bool(true));
            }
            let started_at = span.started_at();
            steps.push(Item {
                step: true,
                id: span.str("id").to_owned(),
                started_at,
                end: span.ended_at().flatten().unwrap_or(started_at),
                running: span.running(),
                error: false,
                icon: String::new(),
                app: None,
                server: None,
                name: String::new(),
                value,
            });
            tokens_of.push(tokens.map_or(StepTokens::None, |tokens| {
                StepTokens::Recorded(tokens.clone())
            }));
        }
    } else if node.timed {
        let mut value = Map::new();
        value.insert("kind".into(), Value::from("step"));
        value.insert("id".into(), Value::from(format!("{}:step", node.key)));
        value.insert("startedAt".into(), number_value(node.started_at));
        value.insert("endedAt".into(), number_value(node.ended_at));
        value.insert("tokens".into(), node.tokens.to_value());
        steps.push(Item {
            step: true,
            id: format!("{}:step", node.key),
            started_at: node.started_at,
            end: node.ended_at,
            running: false,
            error: false,
            icon: String::new(),
            app: None,
            server: None,
            name: String::new(),
            value,
        });
        tokens_of.push(StepTokens::Turn(node.tokens.weight()));
    }
    let Some(cost) = node.cost_usd else {
        return Ok(steps);
    };
    if steps.is_empty() {
        return Ok(steps);
    }
    let by_tokens = tokens_of
        .iter()
        .all(|tokens| !matches!(tokens, StepTokens::None));
    let mut weights: Vec<f64> = Vec::with_capacity(steps.len());
    for (step, tokens) in steps.iter().zip(&tokens_of) {
        weights.push(match tokens {
            StepTokens::Recorded(tokens) if by_tokens => step_weight(
                token_number(tokens, "input", false)?,
                token_number(tokens, "cachedInput", false)?,
                token_number(tokens, "cacheWrite", true)?,
                token_number(tokens, "output", false)?,
            ),
            StepTokens::Turn(weight) if by_tokens => *weight,
            _ => js_max(1.0, step.end - step.started_at),
        });
    }
    let total = weights.iter().fold(0.0, |sum, weight| sum + weight);
    let count = steps.len() as f64;
    for (step, weight) in steps.iter_mut().zip(&weights) {
        let share = if total > 0.0 {
            cost * weight / total
        } else {
            cost / count
        };
        step.value.insert("costUsd".into(), number_value(share));
    }
    Ok(steps)
}

/// `toolOf(span)`.
fn tool_of(span: &Span) -> Result<Item, String> {
    let Some(Value::String(name)) = span.0.get("name") else {
        return Err("a tool span whose name is not a string".to_owned());
    };
    let (icon, app, server) = tool_look(name)?;
    let mut value = Map::new();
    value.insert("kind".into(), Value::from("tool"));
    value.insert("id".into(), Value::from(span.str("id")));
    value.insert("name".into(), Value::from(name.clone()));
    value.insert("icon".into(), Value::from(icon.clone()));
    if let Some(app) = &app {
        value.insert("app".into(), Value::from(app.clone()));
    }
    if let Some(server) = &server {
        value.insert("server".into(), Value::from(server.clone()));
    }
    if let Some(detail) = span.0.get("detail").filter(|detail| truthy(Some(detail))) {
        value.insert("detail".into(), detail.clone());
    }
    value.insert("startedAt".into(), span.0["startedAt"].clone());
    if let Some(ended) = span.0.get("endedAt") {
        value.insert("endedAt".into(), ended.clone());
    }
    if let Some(status) = span.0.get("status") {
        value.insert("status".into(), status.clone());
    }
    if let Some(error) = span.0.get("error").filter(|error| truthy(Some(error))) {
        value.insert("error".into(), error.clone());
    }
    if let Some(timed_by) = span.0.get("timedBy") {
        value.insert("timedBy".into(), timed_by.clone());
    }
    if span.running() {
        value.insert("running".into(), Value::Bool(true));
    }
    let started_at = span.started_at();
    Ok(Item {
        step: false,
        id: span.str("id").to_owned(),
        started_at,
        end: span.ended_at().flatten().unwrap_or(started_at),
        running: span.running(),
        error: span.0.get("status").and_then(Value::as_str) == Some("error"),
        icon,
        app,
        server,
        name: name.clone(),
        value,
    })
}

/// `groupKey(tool)`.
fn group_key(item: &Item) -> String {
    let what = item.app.as_deref().or(item.server.as_deref()).unwrap_or(
        if item.icon == "tool" || item.icon == "mcp" {
            &item.name
        } else {
            ""
        },
    );
    format!("{}:{what}", item.icon)
}

/// `groupRuns(items)`: each run of [`GROUP_MIN`] or more same-kind tools, with the AI steps
/// between them, folds into one group. Each answer is placed by its start.
fn group_runs(items: Vec<Item>) -> Vec<(f64, Value)> {
    let mut out = Vec::new();
    let mut items: Vec<Option<Item>> = items.into_iter().map(Some).collect();
    let mut index = 0;
    while index < items.len() {
        let first = items[index].as_ref().expect("not taken yet");
        if first.step {
            let item = items[index].take().expect("not taken yet");
            out.push((item.started_at, Value::Object(item.value)));
            index += 1;
            continue;
        }
        let key = group_key(first);
        let mut last = index;
        let mut count = 1;
        for (probe, slot) in items.iter().enumerate().skip(index + 1) {
            let item = slot.as_ref().expect("not taken yet");
            if item.step {
                continue;
            }
            if group_key(item) != key {
                break;
            }
            last = probe;
            count += 1;
        }
        if count < GROUP_MIN {
            let item = items[index].take().expect("not taken yet");
            out.push((item.started_at, Value::Object(item.value)));
            index += 1;
            continue;
        }
        let children: Vec<Item> = items[index..=last]
            .iter_mut()
            .map(|item| item.take().expect("not taken yet"))
            .collect();
        let first = &children[0];
        let running = children.iter().any(|child| child.running);
        let mut group = Map::new();
        group.insert("kind".into(), Value::from("group"));
        group.insert("id".into(), Value::from(format!("group:{}", first.id)));
        group.insert("icon".into(), Value::from(first.icon.clone()));
        group.insert("name".into(), Value::from(first.name.clone()));
        if let Some(app) = first.app.as_ref().filter(|app| !app.is_empty()) {
            group.insert("app".into(), Value::from(app.clone()));
        }
        if let Some(server) = first.server.as_ref().filter(|server| !server.is_empty()) {
            group.insert("server".into(), Value::from(server.clone()));
        }
        group.insert("count".into(), Value::from(count));
        group.insert(
            "errors".into(),
            Value::from(
                children
                    .iter()
                    .filter(|child| !child.step && child.error)
                    .count(),
            ),
        );
        group.insert("startedAt".into(), first.value["startedAt"].clone());
        if running {
            group.insert("running".into(), Value::Bool(true));
        } else {
            let end = children
                .iter()
                .map(|child| child.end)
                .fold(f64::NEG_INFINITY, js_max);
            group.insert("endedAt".into(), number_value(end));
        }
        let started_at = first.started_at;
        group.insert(
            "children".into(),
            Value::Array(
                children
                    .into_iter()
                    .map(|child| Value::Object(child.value))
                    .collect(),
            ),
        );
        out.push((started_at, Value::Object(group)));
        index = last + 1;
    }
    out
}

/// `traceTurn(node, spans)`.
fn trace_turn(
    forest: &Forest,
    at: usize,
    spans: &HashMap<String, Vec<Span>>,
) -> Result<Value, String> {
    let node = &forest.nodes[at];
    let own: &[Span] = spans.get(&node.key).map_or(&[], Vec::as_slice);
    let mut items = steps_of(node, own)?;
    for span in own.iter().filter(|span| span.str("kind") == "tool") {
        items.push(tool_of(span)?);
    }
    // `a.startedAt - b.startedAt || (a.kind === "step" ? -1 : 1)`: two steps at one moment each
    // come first, which the original's sort settles by its own steps.
    for (index, item) in items.iter().enumerate() {
        if item.step
            && items[index + 1..]
                .iter()
                .any(|other| other.step && other.started_at == item.started_at)
        {
            return Err("two AI steps of one turn that start in the same millisecond".to_owned());
        }
    }
    items.sort_by(|a, b| {
        order_of(a.started_at - b.started_at).then(match (a.step, b.step) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => std::cmp::Ordering::Equal,
        })
    });
    let mut children = group_runs(items);
    for child in &node.children {
        children.push((
            forest.nodes[*child].started_at,
            trace_turn(forest, *child, spans)?,
        ));
    }
    children.sort_by(|a, b| order_of(a.0 - b.0));
    let mut out = Map::new();
    out.insert("kind".into(), Value::from("turn"));
    out.insert("id".into(), Value::from(node.key.clone()));
    out.insert("threadId".into(), Value::from(node.thread_id.clone()));
    if let Some(turn_id) = &node.turn_id {
        out.insert("turnId".into(), Value::from(turn_id.clone()));
    }
    out.insert("botId".into(), Value::from(node.bot_id.clone()));
    out.insert("botName".into(), Value::from(node.bot_name.clone()));
    out.insert("model".into(), Value::from(node.model.clone()));
    out.insert("driverKind".into(), Value::from(node.driver_kind.clone()));
    out.insert("startedAt".into(), number_value(node.started_at));
    out.insert("endedAt".into(), number_value(node.ended_at));
    out.insert("timed".into(), Value::Bool(node.timed));
    out.insert("status".into(), Value::from(node.status.clone()));
    if let Some(reason) = &node.reason {
        out.insert("reason".into(), Value::from(reason.clone()));
    }
    out.insert(
        "costUsd".into(),
        node.cost_usd.map_or(Value::Null, number_value),
    );
    if let Some(source) = &node.cost_source {
        out.insert("costSource".into(), Value::from(source.clone()));
    }
    out.insert("tokens".into(), node.tokens.to_value());
    out.insert("usageStatus".into(), Value::from(node.usage_status.clone()));
    if let Some(n) = node.context_tokens {
        out.insert("contextTokens".into(), number_value(n));
    }
    if let Some(n) = node.context_window {
        out.insert("contextWindow".into(), number_value(n));
    }
    out.insert(
        "children".into(),
        Value::Array(children.into_iter().map(|(_, value)| value).collect()),
    );
    Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_is_cut_as_the_original_cuts_it() {
        assert_eq!(clip("  a \n b ").unwrap(), "a b");
        let long = "x".repeat(150);
        assert_eq!(clip(&long).unwrap(), format!("{}…", "x".repeat(139)));
        let exact = "x".repeat(140);
        assert_eq!(clip(&exact).unwrap(), exact);
        // An emoji across units 138 and 139.
        let split = format!("{}😀{}", "x".repeat(138), "y".repeat(5));
        assert!(clip(&split).is_err());
        let whole = format!("{}😀{}", "x".repeat(137), "y".repeat(5));
        assert_eq!(clip(&whole).unwrap(), format!("{}😀…", "x".repeat(137)));
    }

    #[test]
    fn the_line_key_is_the_first_match() {
        assert_eq!(
            line_key(r#"{"kind":"step","id":"a","threadId":"t","turnId":"u","startedAt":1}"#),
            Some(("t", "u"))
        );
        assert_eq!(line_key(r#"{"threadId":"t","x":1,"turnId":"u"}"#), None);
        assert_eq!(
            line_key(r#"{"threadId":"a"b","threadId":"t","turnId":"u"}"#),
            Some(("t", "u"))
        );
    }

    #[test]
    fn tools_look_as_the_original_draws_them() {
        let look = |name: &str| tool_look(name).unwrap();
        assert_eq!(
            look("GMAIL_SEND_EMAIL"),
            ("app".into(), Some("gmail".into()), None)
        );
        assert_eq!(look("COMPOSIO_SEARCH_TOOLS"), ("app".into(), None, None));
        assert_eq!(look("mcp__own_apps__x"), ("app".into(), None, None));
        assert_eq!(
            look("mcp__browser__snapshot"),
            ("browser".into(), None, None)
        );
        assert_eq!(look("Bash"), ("terminal".into(), None, None));
        assert_eq!(look("mcp__phone__tap"), ("phone".into(), None, None));
        assert_eq!(
            look("mcp__github__list_prs"),
            ("mcp".into(), None, Some("github".into()))
        );
        assert_eq!(look("mcp__agents__use_tool"), ("tool".into(), None, None));
        assert_eq!(look("something"), ("tool".into(), None, None));
        assert_eq!(look("daily_trigger_set"), ("routine".into(), None, None));
        assert!(tool_look("mcp__constructor__x").is_err());
    }

    #[test]
    fn uri_components_decode_as_javascript_decodes_them() {
        assert_eq!(decode_uri_component("a%2Fb%7E").as_deref(), Some("a/b~"));
        assert_eq!(decode_uri_component("%E2%82%AC").as_deref(), Some("€"));
        assert_eq!(decode_uri_component("%E2%82"), None);
        assert_eq!(decode_uri_component("%zz"), None);
        assert_eq!(decode_uri_component("%"), None);
    }
}
