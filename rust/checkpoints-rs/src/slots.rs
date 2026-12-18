//! `server/job-slots.ts` as far as checkpoints use it: at most `limit` git processes at once across
//! all bots, the rest in arrival order (`checkpointGitSlots`, sized by `OMB_CHECKPOINT_GIT_MAX`).
//!
//! A place in the queue is taken when the job is asked for, not when it is first awaited: the
//! original's `run()` calls `slot()` before its first `await`, so the order of the calls is the order
//! of the gits. `urgent`, `interactive` and `onWait` are not ported: checkpoints pass none of them.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;

use crate::stop::{self, StopSignal};

/// `slotLimit(raw, fallback)`: a whole number from 1 to 64 in `raw`, else `fallback`.
pub fn slot_limit(raw: Option<&str>, fallback: usize) -> usize {
    let Some(raw) = raw else { return fallback };
    let parsed = crate::js::number(raw);
    if !crate::js::trim(raw).is_empty() && parsed.fract() == 0.0 && (1.0..=64.0).contains(&parsed) {
        parsed as usize
    } else {
        fallback
    }
}

#[derive(Default)]
struct Queue {
    running: usize,
    waiting: VecDeque<(u64, oneshot::Sender<()>)>,
    next: u64,
}

pub(crate) struct JobSlots {
    limit: usize,
    queue: Mutex<Queue>,
}

/// A place taken in the queue: free at once, or handed over by a job that ends.
pub(crate) enum Place {
    Free,
    Waiting(u64, oneshot::Receiver<()>),
    /// The signal was aborted before the place was asked for.
    Aborted,
}

/// A running job's slot, given back when dropped.
pub(crate) struct Slot(Arc<JobSlots>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl JobSlots {
    pub(crate) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            queue: Mutex::new(Queue::default()),
        })
    }

    /// The synchronous part of `slot()`.
    pub(crate) fn place(&self, signal: Option<&StopSignal>) -> Place {
        if stop::aborted(signal) {
            return Place::Aborted;
        }
        let mut queue = self.queue.lock().expect("slots");
        if queue.running < self.limit {
            queue.running += 1;
            return Place::Free;
        }
        let (start, started) = oneshot::channel();
        let id = queue.next;
        queue.next += 1;
        queue.waiting.push_back((id, start));
        Place::Waiting(id, started)
    }

    /// Waits for the place; `None` when the signal was aborted first, and the place is given up.
    pub(crate) async fn enter(
        self: &Arc<Self>,
        place: Place,
        signal: Option<&StopSignal>,
    ) -> Option<Slot> {
        match place {
            Place::Aborted => None,
            Place::Free => Some(Slot(self.clone())),
            Place::Waiting(id, mut started) => {
                tokio::select! {
                    biased;
                    handed = &mut started => {
                        // A sender dropped without sending cannot happen: release() sends or keeps it queued.
                        handed.ok().map(|()| Slot(self.clone()))
                    }
                    () = stop::wait(signal) => {
                        let mut queue = self.queue.lock().expect("slots");
                        match queue.waiting.iter().position(|(other, _)| *other == id) {
                            Some(at) => {
                                queue.waiting.remove(at);
                                None
                            }
                            // Handed a slot in the same moment: `running` already counts it.
                            None => Some(Slot(self.clone())),
                        }
                    }
                }
            }
        }
    }

    fn release(&self) {
        let mut queue = self.queue.lock().expect("slots");
        queue.running -= 1;
        if queue.running >= self.limit {
            return;
        }
        while let Some((_, start)) = queue.waiting.pop_front() {
            queue.running += 1;
            if start.send(()).is_ok() {
                return;
            }
            // Its task is gone (the runtime is shutting down): the next one waiting takes the slot.
            queue.running -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hands_slots_over_in_arrival_order() {
        let slots = JobSlots::new(1);
        let first = slots.enter(slots.place(None), None).await.expect("free");
        let second = slots.place(None);
        let third = slots.place(None);
        assert!(matches!(second, Place::Waiting(..)));
        drop(first);
        let second = slots.enter(second, None).await.expect("handed");
        let stopped = StopSignal::new();
        let fourth = slots.place(Some(&stopped));
        stopped.abort();
        assert!(slots.enter(fourth, Some(&stopped)).await.is_none());
        drop(second);
        assert!(slots.enter(third, None).await.is_some());
        assert_eq!(slots.queue.lock().unwrap().running, 0);
    }

    #[test]
    fn an_aborted_signal_takes_no_place() {
        let slots = JobSlots::new(1);
        let stopped = StopSignal::new();
        stopped.abort();
        assert!(matches!(slots.place(Some(&stopped)), Place::Aborted));
        assert_eq!(slots.queue.lock().unwrap().running, 0);
    }
}
