use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use sculith_util::host_static::HostStatic;
use tokio::sync::Notify;

// A roster verified during a tracking pass stays usable until a viewer leaves.
// A change in another world only costs one pass on the ordinary per-viewer path.
pub static VIEWER_CHANGES: HostStatic<AtomicU64> = HostStatic::new(AtomicU64::new(0));

#[must_use]
pub fn viewer_changes() -> u64 {
    VIEWER_CHANGES.load(Ordering::Acquire)
}

#[derive(Debug, Default)]
#[repr(transparent)]
pub struct InitialSpawn(AtomicBool);

impl InitialSpawn {
    #[must_use]
    pub fn load(&self, order: Ordering) -> bool {
        self.0.load(order)
    }

    pub fn store(&self, ready: bool, order: Ordering) {
        self.0.store(ready, order);
        // Only a positive readiness check is cached.
        if !ready {
            VIEWER_CHANGES.fetch_add(1, Ordering::Release);
        }
    }
}

/// A one-way shutdown signal shared by the socket and its writers.
#[derive(Debug, Default)]
pub(super) struct CloseSignal {
    closed: AtomicBool,
    waiters: Notify,
}

impl CloseSignal {
    #[inline]
    pub(super) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Returns true to the caller that initiated shutdown.
    pub(super) fn close(&self) -> bool {
        if self.closed.swap(true, Ordering::AcqRel) {
            return false;
        }
        VIEWER_CHANGES.fetch_add(1, Ordering::Release);
        self.waiters.notify_waiters();
        true
    }

    pub(super) async fn wait(&self) {
        // Notified observes notify_waiters from its creation, even before its first poll.
        let notified = self.waiters.notified();
        if !self.is_closed() {
            notified.await;
        }
    }
}

/// One shared close signal for login, play and the socket writer. Java connections
/// only close once and never need a tree of child cancellation tokens.
#[derive(Clone, Debug, Default)]
pub struct ConnectionClose(Arc<CloseSignal>);

impl ConnectionClose {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.is_closed()
    }

    pub fn cancel(&self) {
        self.0.close();
    }

    pub async fn cancelled(&self) {
        self.0.wait().await;
    }
}

#[cfg(test)]
mod tests {
    use super::{CloseSignal, ConnectionClose};
    use std::task::{Context, Poll, Waker};

    #[test]
    fn login_and_writer_clones_observe_the_same_close() {
        let login = ConnectionClose::new();
        let socket = login.clone();
        let writer = login.clone();
        let mut cx = Context::from_waker(Waker::noop());
        let mut pending_write = std::pin::pin!(writer.cancelled());
        assert_eq!(pending_write.as_mut().poll(&mut cx), Poll::Pending);
        assert!(!socket.is_cancelled());
        login.cancel();
        assert!(socket.is_cancelled());
        assert_eq!(pending_write.as_mut().poll(&mut cx), Poll::Ready(()));
        socket.cancel();
        let mut late = std::pin::pin!(socket.cancelled());
        assert_eq!(late.as_mut().poll(&mut cx), Poll::Ready(()));
    }

    #[test]
    fn close_wakes_existing_waiters_and_is_visible_to_late_waiters() {
        let signal = CloseSignal::default();
        let mut cx = Context::from_waker(Waker::noop());
        let mut first = std::pin::pin!(signal.wait());
        let mut second = std::pin::pin!(signal.wait());
        assert!(!signal.is_closed());
        assert_eq!(first.as_mut().poll(&mut cx), Poll::Pending);
        assert_eq!(second.as_mut().poll(&mut cx), Poll::Pending);
        assert!(signal.close());
        assert!(signal.is_closed());
        assert!(!signal.close());
        assert_eq!(first.as_mut().poll(&mut cx), Poll::Ready(()));
        assert_eq!(second.as_mut().poll(&mut cx), Poll::Ready(()));
        assert_eq!(std::pin::pin!(signal.wait()).poll(&mut cx), Poll::Ready(()));
    }
}
