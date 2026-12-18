//! Port of `server/host/sse-replay.ts`, `server/host/bot-frames.ts`
//! (`takesFrame`), `server/sse-fanout.ts` (`deliverSseFrame`) and `cursorSeq`
//! in `server/index.ts` (F11).

use crate::js;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::Arc;

pub const REPLAY_MAX_FRAMES: usize = 500;
pub const REPLAY_MAX_CHARS: usize = 8_000_000;
pub const SSE_MAX_BUFFERED_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameForm {
    Thread,
    Whole,
}

pub fn takes_frame(thread_frames: bool, form: Option<FrameForm>) -> bool {
    form.is_none_or(|form| (form == FrameForm::Thread) == thread_frames)
}

#[derive(Debug, Clone)]
pub struct ReplayFrame {
    pub seq: u64,
    pub kind: String,
    /// What admin streams get.
    pub frame: Option<Arc<str>>,
    /// What member streams get; `None` withholds it.
    pub client_frame: Option<Arc<str>>,
    /// Whether the payload is retained beside its serialization.
    pub has_payload: bool,
    pub person: Option<String>,
    pub form: Option<FrameForm>,
}

fn retained_chars(entry: &ReplayFrame) -> usize {
    let frame = entry.frame.as_deref().map_or(0, js::utf16_len);
    let client = if entry.client_frame == entry.frame {
        0
    } else {
        entry.client_frame.as_deref().map_or(0, js::utf16_len)
    };
    frame + client + if entry.has_payload { frame } else { 0 }
}

pub struct ReplayBuffer {
    frames: VecDeque<(ReplayFrame, Option<Value>, usize)>,
    chars: usize,
    max_frames: usize,
    max_chars: usize,
}

impl Default for ReplayBuffer {
    fn default() -> Self {
        Self::new(REPLAY_MAX_FRAMES, REPLAY_MAX_CHARS)
    }
}

impl ReplayBuffer {
    pub fn new(max_frames: usize, max_chars: usize) -> Self {
        Self {
            frames: VecDeque::new(),
            chars: 0,
            max_frames,
            max_chars,
        }
    }

    /// Live-only kinds keep their sequence slot and lose their frame.
    pub fn push(&mut self, entry: ReplayFrame) {
        self.push_with_payload(entry, None);
    }

    /// Retains the raw JSON payload beside the serialized frames so per-member replay can re-apply
    /// visibility filtering (`server/index.ts:4681, 14538-14543`). Live-only kinds drop payload too.
    pub fn push_with_payload(&mut self, mut entry: ReplayFrame, mut payload: Option<Value>) {
        if matches!(entry.kind.as_str(), "screen" | "power") {
            entry.frame = None;
            entry.client_frame = None;
            entry.has_payload = false;
            payload = None;
        }
        let chars = retained_chars(&entry);
        self.chars += chars;
        self.frames.push_back((entry, payload, chars));
        while self.frames.len() > 1
            && (self.frames.len() > self.max_frames || self.chars > self.max_chars)
        {
            if let Some((_, _, chars)) = self.frames.pop_front() {
                self.chars -= chars;
            }
        }
    }

    pub fn covers(&self, since: u64, last_seq: u64) -> bool {
        self.frames
            .front()
            .map_or(since == last_seq, |(oldest, _, _)| oldest.seq <= since + 1)
    }

    pub fn iter(&self) -> impl Iterator<Item = &ReplayFrame> {
        self.frames.iter().map(|(frame, _, _)| frame)
    }

    pub fn iter_with_payload(&self) -> impl Iterator<Item = (&ReplayFrame, Option<&Value>)> {
        self.frames
            .iter()
            .map(|(frame, payload, _)| (frame, payload.as_ref()))
    }
}

/// The sequence in a `stream:seq` cursor, or `None` for another stream's.
pub fn cursor_seq(stream_id: &str, raw: Option<&str>) -> Option<u64> {
    let mut parts = raw.filter(|r| !r.is_empty())?.split(':');
    if parts.next() != Some(stream_id) {
        return None;
    }
    let seq = js::to_number(parts.next()?)?;
    (seq.fract() == 0.0 && (0.0..=js::MAX_SAFE_INTEGER).contains(&seq)).then_some(seq as u64)
}

/// `data: {...payload, seq}`: an existing `seq` key keeps its place.
pub fn event_frame(stream_id: &str, seq: u64, payload: &Value) -> String {
    let mut payload = payload.as_object().cloned().unwrap_or_default();
    payload.insert("seq".to_owned(), json!(seq));
    format!(
        "id: {stream_id}:{seq}\ndata: {}\n\n",
        js::stringify(&Value::Object(payload))
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Sent,
    Dropped,
    Disconnected,
}

/// `write` answers whether the stream can take more, or `None` when it died.
pub fn deliver(
    backpressured: &mut bool,
    queued_bytes: usize,
    kind: &str,
    write: impl FnOnce() -> Option<bool>,
) -> Delivery {
    if queued_bytes > SSE_MAX_BUFFERED_BYTES {
        return Delivery::Disconnected;
    }
    if *backpressured && kind == "screen" {
        return Delivery::Dropped;
    }
    match write() {
        None => Delivery::Disconnected,
        Some(can_take_more) => {
            *backpressured |= !can_take_more;
            Delivery::Sent
        }
    }
}
