//! Cloneable cancellation and retry-delay controls.

use super::*;

/// Cloneable control for cancelling only an automatic retry delay. This does
/// not cancel the surrounding prompt or an in-flight provider request.
#[derive(Clone, Default)]
pub struct RetryControlHandle(pub(crate) Arc<Mutex<Option<CancellationToken>>>);

impl RetryControlHandle {
    pub(crate) fn begin_retry_delay(&self) -> CancellationToken {
        let token = CancellationToken::new();
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(token.clone());
        token
    }

    pub(crate) fn clear_retry_delay(&self) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Cancel a pending retry delay. This is a no-op when no retry is pending.
    pub fn abort_retry(&self) {
        let token = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(token) = token {
            token.cancel();
        }
    }
}

/// A cloneable signal that asks an in-flight agent prompt to stop.
///
/// Cancellation is cooperative at the agent boundary. The conversation keeps
/// streamed provider output when available and records an aborted assistant
/// turn before returning successfully.
#[derive(Clone, Debug)]
pub struct CancellationToken {
    pub(crate) cancelled: watch::Sender<bool>,
}

impl CancellationToken {
    /// Create a token that has not been cancelled.
    pub fn new() -> Self {
        let (cancelled, _) = watch::channel(false);
        Self { cancelled }
    }

    /// Request cancellation. This operation is synchronous and idempotent.
    pub fn cancel(&self) {
        self.cancelled.send_replace(true);
    }

    /// Check whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        *self.cancelled.borrow()
    }

    /// Wait until cancellation is requested.
    pub async fn cancelled(&self) {
        let mut receiver = self.cancelled.subscribe();
        loop {
            if *receiver.borrow_and_update() {
                return;
            }
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}
