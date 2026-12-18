//! What happens to an engine's event between the driver that emits it and everyone who hears it:
//! the event bus of `server/harness/bus.ts`, for one thread's turn.
//!
//! - Reply text is keyed by its message (`TextItems`, `server/harness/text-items.ts`): the words of
//!   one message share an id minted at its first visible word.
//! - A tool call that starts gets its step (`LiveSteps.observe`, `server/harness/live-steps.ts`), and
//!   the status line is told once the call's own start has gone out (`announce`), no more than one
//!   frame in 400 ms and never the same words twice (`ProgressGate`).
//! - Streamed words are merged: a `content.delta` waits up to 50 ms for more of the same stream, and
//!   anything else on the thread sends it first.
//!
//! Not ported: a long call's signs of life after a minute (its output's last lines, what its
//! processes show), an engine's `item.output` reports, and the event log on disk.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::js::{Obj, get, get_str, iso, new_id, now_ms, trim};
use crate::tools::tool_step;

/// `DELTA_MERGE_MS`, `PROGRESS_FRAME_MS`.
const DELTA_MERGE: Duration = Duration::from_millis(50);
const PROGRESS_FRAME: Duration = Duration::from_millis(400);

/// `STATUS_LINE_EVENTS`: what changes the chat's status line, and so makes a waiting report stale.
const STATUS_LINE_EVENTS: [&str; 5] = [
    "turn.started",
    "content.delta",
    "item.started",
    "item.completed",
    "request.opened",
];

fn kind(event: &Obj) -> &str {
    get_str(event, "type").unwrap_or("")
}

/// `isTerminalEvent`.
fn is_terminal(event: &Obj) -> bool {
    matches!(
        kind(event),
        "turn.completed" | "cap.exhausted" | "session.exited"
    ) || (kind(event) == "runtime.error" && event.get("terminal") == Some(&Value::Bool(true)))
}

/// `sameStream`: two deltas that are more of the same words.
fn same_stream(a: &Obj, b: &Obj) -> bool {
    [
        "provider",
        "providerInstanceId",
        "turnId",
        "itemId",
        "streamKind",
        "synthetic",
    ]
    .iter()
    .all(|key| get(a, key) == get(b, key))
}

/// `progressSize`: the size the status line shows: whole KB under a megabyte, tenths of a MB above,
/// nothing under 1 KB.
fn progress_size(bytes: Option<f64>) -> String {
    match bytes.filter(|bytes| bytes.is_finite() && *bytes >= 1024.0) {
        None => String::new(),
        Some(bytes) if bytes < 1024.0 * 1024.0 => format!("{}kb", (bytes / 1024.0).floor()),
        Some(bytes) => {
            let tenths = (bytes / (1024.0 * 1024.0) * 10.0).floor() / 10.0;
            format!("{}mb", crate::js::stringify(&json!(tenths)))
        }
    }
}

/// `progressKey`: two reports that read the same on screen share a key. (A long call's signs of
/// life, `quiet` and `tail`, are not ported and so are never part of it.)
fn progress_key(event: &Obj) -> String {
    let text = |key: &str| get_str(event, key).unwrap_or("");
    let size = progress_size(get(event, "bytes").and_then(Value::as_f64));
    [
        text("turnId"),
        text("itemId"),
        text("activity"),
        text("tool"),
        text("file"),
        size.as_str(),
        text("target"),
        text("detail"),
        "",
        "",
    ]
    .join("|")
}

#[derive(Default)]
struct Gate {
    shown: String,
    sent_at: Option<Instant>,
    /// A report waiting for the frame window to end, and when it does.
    pending: Option<Obj>,
    due: Option<Instant>,
}

/// One thread's turn on the bus.
pub struct Bus {
    instance_id: String,
    /// The message the reply's words belong to now (`TextItems.active`).
    text_item: Option<String>,
    /// A delta waiting to be merged with more of its stream, and when it goes out regardless.
    pending_text: Option<(Obj, Instant)>,
    /// The status-line frame of each running tool call that has a step (`LiveSteps`).
    calls: HashMap<String, Obj>,
    gate: Gate,
}

impl Bus {
    pub fn new(instance_id: &str) -> Self {
        Self {
            instance_id: instance_id.to_owned(),
            text_item: None,
            pending_text: None,
            calls: HashMap::new(),
            gate: Gate::default(),
        }
    }

    /// `publish`: an event from the driver. What comes back is what is delivered now, in order.
    pub fn publish(&mut self, mut event: Obj, now: Instant) -> Vec<Obj> {
        // An adapter's event is stamped with its instance as it is attached.
        event.insert("providerInstanceId".into(), json!(self.instance_id));
        let Some(mut event) = self.stamp_text(event) else {
            return Vec::new();
        };
        if kind(&event) == "turn.progress" {
            // The engine's own report about a call: it reads as the call's step once that is known.
            let report = self.with_step_words(event);
            return self.offer(report, now);
        }
        let terminal = is_terminal(&event);
        self.observe_step(&mut event, terminal);
        if STATUS_LINE_EVENTS.contains(&kind(&event)) || terminal {
            // Anything else the thread says is newer than a waiting report.
            self.gate.pending = None;
            self.gate.due = None;
            self.gate.shown.clear();
            if terminal {
                self.gate = Gate::default();
            }
        }
        if kind(&event) == "content.delta" {
            if let Some((waiting, _)) = &mut self.pending_text
                && same_stream(waiting, &event)
            {
                let merged = format!(
                    "{}{}",
                    get_str(waiting, "delta").unwrap_or(""),
                    get_str(&event, "delta").unwrap_or("")
                );
                waiting.insert("delta".into(), json!(merged));
                return Vec::new();
            }
            let out = self.flush_text();
            self.pending_text = Some((event, now + DELTA_MERGE));
            return out;
        }
        let mut out = self.flush_text();
        let announced = (kind(&event) == "item.started")
            .then(|| get_str(&event, "itemId").and_then(|item| self.calls.get(item)))
            .flatten()
            .cloned();
        out.push(event);
        if let Some(frame) = announced {
            // The status-line frame of a call that just started, after the call's own start event.
            let mut report = frame;
            report.insert("eventId".into(), json!(new_id()));
            report.insert("createdAt".into(), json!(iso(now_ms())));
            out.extend(self.offer(report, now));
        }
        out
    }

    /// When something held here goes out by itself.
    pub fn deadline(&self) -> Option<Instant> {
        match (
            self.pending_text.as_ref().map(|(_, due)| *due),
            self.gate.due,
        ) {
            (Some(text), Some(gate)) => Some(text.min(gate)),
            (text, gate) => text.or(gate),
        }
    }

    /// What is due at `now`.
    pub fn due(&mut self, now: Instant) -> Vec<Obj> {
        let mut out = Vec::new();
        if self
            .pending_text
            .as_ref()
            .is_some_and(|(_, due)| *due <= now)
        {
            out.extend(self.flush_text());
        }
        if self.gate.due.is_some_and(|due| due <= now) {
            self.gate.due = None;
            if let Some(report) = self.gate.pending.take() {
                out.extend(self.flush_text());
                self.gate.shown = progress_key(&report);
                self.gate.sent_at = Some(now);
                out.push(report);
            }
        }
        out
    }

    fn flush_text(&mut self) -> Vec<Obj> {
        self.pending_text
            .take()
            .map(|(event, _)| event)
            .into_iter()
            .collect()
    }

    /// `TextItems.stamp`: `None` for a delta that carries nothing yet (white space before any word).
    fn stamp_text(&mut self, mut event: Obj) -> Option<Obj> {
        let boundary = matches!(
            kind(&event),
            "turn.started" | "turn.completed" | "cap.exhausted" | "session.exited"
        ) || is_terminal(&event);
        let tool_start =
            kind(&event) == "item.started" && get_str(&event, "itemType") == Some("tool");
        if boundary || tool_start {
            self.text_item = None;
            return Some(event);
        }
        let words = get_str(&event, "streamKind") == Some("assistant_text")
            || get_str(&event, "itemType") == Some("assistant_text");
        match kind(&event) {
            "content.delta" if words => {
                let blank = trim(get_str(&event, "delta").unwrap_or("")).is_empty();
                let item = match &self.text_item {
                    Some(item) => item.clone(),
                    // White space before a message's first word opens nothing: a tool may follow.
                    None if blank => return None,
                    None => self.text_item.insert(format!("text-{}", new_id())).clone(),
                };
                event.insert("itemId".into(), json!(item));
            }
            "item.completed" if words => {
                let item = self
                    .text_item
                    .take()
                    .unwrap_or_else(|| format!("text-{}", new_id()));
                event.insert("itemId".into(), json!(item));
            }
            _ => {}
        }
        Some(event)
    }

    /// `LiveSteps.observe`: a tool call starting gets its step, if it has one; a call's end, or its
    /// turn's, forgets it.
    fn observe_step(&mut self, event: &mut Obj, terminal: bool) {
        if terminal {
            self.calls.clear();
            return;
        }
        let tool = get_str(event, "itemType") == Some("tool");
        let Some(item) = get_str(event, "itemId").map(str::to_owned) else {
            return;
        };
        match kind(event) {
            "item.completed" if tool => {
                self.calls.remove(&item);
            }
            "item.started" if tool => {
                let Some(step) = tool_step(
                    get_str(event, "title").unwrap_or(""),
                    get_str(event, "summary"),
                    get_str(event, "input"),
                ) else {
                    return;
                };
                let mut frame = Obj::new();
                frame.insert("eventId".into(), json!(new_id()));
                for key in [
                    "provider",
                    "providerInstanceId",
                    "threadId",
                    "createdAt",
                    "turnId",
                ] {
                    if let Some(value) = get(event, key) {
                        frame.insert(key.into(), value.clone());
                    }
                }
                frame.insert("itemId".into(), json!(item));
                frame.insert("type".into(), json!("turn.progress"));
                crate::js::assign(&mut frame, &crate::js::obj(step.to_json()));
                self.calls.insert(item, frame);
                event.insert("step".into(), step.to_json());
            }
            _ => {}
        }
    }

    /// `LiveSteps.progress`: a report about a call whose step is known says the step's words, and no
    /// longer names the tool.
    fn with_step_words(&self, mut report: Obj) -> Obj {
        let Some(frame) = get_str(&report, "itemId").and_then(|item| self.calls.get(item)) else {
            return report;
        };
        report.shift_remove("tool");
        for key in ["activity", "target", "detail"] {
            if let Some(value) = get(frame, key) {
                report.insert(key.into(), value.clone());
            }
        }
        report
    }

    /// `ProgressGate.offer`: a report that reads like the last one sent is dropped; a new one goes
    /// now, or when the thread's frame window ends.
    fn offer(&mut self, report: Obj, now: Instant) -> Vec<Obj> {
        let key = progress_key(&report);
        if key == self.gate.shown {
            self.gate.pending = None;
            return Vec::new();
        }
        let window_ends = self.gate.sent_at.map(|sent| sent + PROGRESS_FRAME);
        match window_ends {
            Some(ends) if ends > now => {
                self.gate.pending = Some(report);
                self.gate.due.get_or_insert(ends);
                Vec::new()
            }
            _ => {
                self.gate.pending = None;
                self.gate.due = None;
                self.gate.shown = key;
                self.gate.sent_at = Some(now);
                let mut out = self.flush_text();
                out.push(report);
                out
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::js::obj;

    fn event(kind: &str, fields: Value) -> Obj {
        let mut event = obj(
            json!({ "eventId": new_id(), "provider": "claudeAgent", "threadId": "T", "turnId": "U", "createdAt": "now", "type": kind }),
        );
        crate::js::assign(&mut event, &obj(fields));
        event
    }

    fn kinds(events: &[Obj]) -> Vec<String> {
        events
            .iter()
            .map(|event| {
                format!(
                    "{}:{}",
                    kind(event),
                    get_str(event, "delta")
                        .or_else(|| get_str(event, "target"))
                        .unwrap_or("")
                )
            })
            .collect()
    }

    #[test]
    fn streamed_words_are_merged_and_keyed_by_their_message() {
        let start = Instant::now();
        let mut bus = Bus::new("claude");
        let delta = |text: &str| {
            event(
                "content.delta",
                json!({ "streamKind": "assistant_text", "delta": text }),
            )
        };
        // White space before any word opens nothing.
        assert!(bus.publish(delta("  "), start).is_empty());
        assert!(bus.publish(delta("Hello"), start).is_empty());
        assert!(bus.publish(delta(", world"), start).is_empty());
        assert_eq!(bus.deadline(), Some(start + DELTA_MERGE));
        // The message's end sends the merged words first, under the same id.
        let out = bus.publish(
            event(
                "item.completed",
                json!({ "itemType": "assistant_text", "text": "Hello, world" }),
            ),
            start + Duration::from_millis(10),
        );
        assert_eq!(
            kinds(&out),
            ["content.delta:Hello, world", "item.completed:"]
        );
        assert_eq!(out[0]["itemId"], out[1]["itemId"]);
        assert!(
            out[0]["itemId"]
                .as_str()
                .is_some_and(|id| id.starts_with("text-"))
        );
        assert_eq!(out[0]["providerInstanceId"], json!("claude"));
        // The next message has an id of its own; thinking is another stream and has none.
        let thinking = event(
            "content.delta",
            json!({ "streamKind": "reasoning_text", "delta": "hm" }),
        );
        assert!(bus.publish(thinking, start).is_empty());
        let next = bus.publish(delta("Next"), start);
        assert_eq!(kinds(&next), ["content.delta:hm"]);
        assert_eq!(next[0].get("itemId"), None);
        // Left alone, a delta goes out when its 50 ms are over.
        assert!(bus.due(start + Duration::from_millis(49)).is_empty());
        let late = bus.due(start + DELTA_MERGE);
        assert_eq!(kinds(&late), ["content.delta:Next"]);
        assert_ne!(late[0]["itemId"], out[0]["itemId"]);
        assert_eq!(bus.deadline(), None);
    }

    #[test]
    fn a_tool_call_gets_its_step_and_the_status_line_one_frame_at_a_time() {
        let start = Instant::now();
        let mut bus = Bus::new("claude");
        let call = |id: &str, command: &str| {
            event(
                "item.started",
                json!({ "itemType": "tool", "itemId": id, "title": "Bash", "summary": command, "input": "{}" }),
            )
        };
        let first = bus.publish(call("a", "ls -la"), start);
        assert_eq!(kinds(&first), ["item.started:", "turn.progress:ls"]);
        assert_eq!(
            first[0]["step"],
            json!({ "activity": "command", "target": "ls", "detail": "ls -la" })
        );
        let keys: Vec<&str> = first[1].keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "eventId",
                "provider",
                "providerInstanceId",
                "threadId",
                "createdAt",
                "turnId",
                "itemId",
                "type",
                "activity",
                "target",
                "detail"
            ]
        );
        // A second call inside the frame window waits, and its own end makes the report stale.
        let second = bus.publish(call("b", "make all"), start + Duration::from_millis(5));
        assert_eq!(kinds(&second), ["item.started:"]);
        assert_eq!(bus.deadline(), Some(start + PROGRESS_FRAME));
        let done = event(
            "item.completed",
            json!({ "itemType": "tool", "itemId": "b", "ok": true }),
        );
        assert_eq!(
            kinds(&bus.publish(done, start + Duration::from_millis(9))),
            ["item.completed:"]
        );
        assert!(bus.due(start + PROGRESS_FRAME).is_empty());
        // One that is still running when the window ends is told then.
        let third = bus.publish(call("c", "cargo test"), start + Duration::from_millis(420));
        assert_eq!(kinds(&third), ["item.started:", "turn.progress:cargo test"]);
        let fourth = bus.publish(call("d", "npm test"), start + Duration::from_millis(430));
        assert_eq!(kinds(&fourth), ["item.started:"]);
        assert!(bus.due(start + Duration::from_millis(819)).is_empty());
        let told = bus.due(start + Duration::from_millis(820));
        assert_eq!(kinds(&told), ["turn.progress:npm test"]);
        assert_eq!(told[0]["itemId"], json!("d"));
        assert_eq!(bus.deadline(), None);
        // A size under 1 KB does not show, so a report that only grew by it reads the same.
        assert_eq!(progress_size(Some(1023.0)), "");
        assert_eq!(progress_size(Some(1024.0 * 3.5)), "3kb");
        assert_eq!(progress_size(Some(1024.0 * 1024.0 * 2.57)), "2.5mb");
        assert_eq!(progress_size(Some(1024.0 * 1024.0 * 3.0)), "3mb");
        // A tool without a step has no frame.
        let plain = event(
            "item.started",
            json!({ "itemType": "tool", "itemId": "e", "title": "Task", "input": "{}" }),
        );
        let out = bus.publish(plain, start + Duration::from_secs(2));
        assert_eq!(kinds(&out), ["item.started:"]);
        assert_eq!(out[0].get("step"), None);
    }

    #[test]
    fn an_engines_own_report_reads_as_the_calls_step_once_it_has_started() {
        let start = Instant::now();
        let mut bus = Bus::new("claude");
        let draft = |bytes: u64| {
            event(
                "turn.progress",
                json!({ "activity": "command", "itemId": "a", "bytes": bytes }),
            )
        };
        // The call's input as it is written: told once, since a few more bytes read the same.
        let first = bus.publish(draft(0), start);
        assert_eq!(kinds(&first), ["turn.progress:"]);
        assert_eq!(first[0]["bytes"], json!(0));
        assert!(
            bus.publish(draft(27), start + Duration::from_millis(1))
                .is_empty()
        );
        // The call itself: its start goes out at once, its step when the frame window ends.
        let call = event(
            "item.started",
            json!({ "itemType": "tool", "itemId": "a", "title": "Bash", "summary": "sleep 600", "input": "{}" }),
        );
        let started = bus.publish(call, start + Duration::from_millis(2));
        assert_eq!(kinds(&started), ["item.started:"]);
        let told = bus.due(start + PROGRESS_FRAME);
        assert_eq!(kinds(&told), ["turn.progress:sleep 600"]);
        // A later report of the engine's about that call says the step's words and names no tool.
        let late = event(
            "turn.progress",
            json!({ "activity": "tool", "tool": "Bash", "itemId": "a", "bytes": 4096 }),
        );
        let out = bus.publish(late, start + Duration::from_secs(1));
        assert_eq!(kinds(&out), ["turn.progress:sleep 600"]);
        assert_eq!(out[0].get("tool"), None);
        assert_eq!(out[0]["activity"], json!("command"));
        assert_eq!(out[0]["bytes"], json!(4096));
    }
}
