//! What the original passes as an `AbortSignal`: a flag that is set once, and that those waiting on
//! it hear. An `AbortController` and its signal are one value here.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::Notify;

/// The text of the `DOMException` an aborted signal carries as its reason.
pub(crate) const ABORTED: &str = "This operation was aborted";

#[derive(Clone, Default)]
pub struct StopSignal(Arc<Inner>);

#[derive(Default)]
struct Inner {
    aborted: AtomicBool,
    heard: Notify,
}

impl StopSignal {
    pub fn new() -> Self {
        Self::default()
    }

    /// `controller.abort()`.
    pub fn abort(&self) {
        if !self.0.aborted.swap(true, Ordering::SeqCst) {
            self.0.heard.notify_waiters();
        }
    }

    /// `signal.aborted`.
    pub fn aborted(&self) -> bool {
        self.0.aborted.load(Ordering::SeqCst)
    }

    /// Resolves once the signal is aborted (at once when it already is).
    pub async fn wait(&self) {
        loop {
            let heard = self.0.heard.notified();
            tokio::pin!(heard);
            heard.as_mut().enable();
            if self.aborted() {
                return;
            }
            heard.await;
        }
    }

    pub(crate) fn same(&self, other: &StopSignal) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// `signal?.aborted`.
pub(crate) fn aborted(signal: Option<&StopSignal>) -> bool {
    signal.is_some_and(StopSignal::aborted)
}

/// Resolves when the signal is aborted; never without a signal.
pub(crate) async fn wait(signal: Option<&StopSignal>) {
    match signal {
        Some(signal) => signal.wait().await,
        None => std::future::pending().await,
    }
}
