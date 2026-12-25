//! Reference-counted in-flight work tracker for bounded graceful draining.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

/// Tracks active work items so graceful shutdown returns immediately when idle.
#[derive(Debug, Default)]
pub(crate) struct DrainTracker {
    active: AtomicUsize,
    idle: Notify,
}

/// RAII guard keeping graceful drain open until the work item finishes or drops.
#[derive(Debug)]
pub struct ActiveWorkGuard {
    tracker: Arc<DrainTracker>,
}

impl DrainTracker {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn enter(self: &Arc<Self>) -> ActiveWorkGuard {
        self.active.fetch_add(1, Ordering::AcqRel);
        ActiveWorkGuard {
            tracker: Arc::clone(self),
        }
    }

    pub(crate) async fn wait_idle(&self) {
        loop {
            if self.active.load(Ordering::Acquire) == 0 {
                return;
            }
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn active_count(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }
}

impl Drop for ActiveWorkGuard {
    fn drop(&mut self) {
        if self.tracker.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.tracker.idle.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn wait_idle_returns_immediately_when_idle() {
        let tracker = DrainTracker::new();
        assert_eq!(tracker.active_count(), 0);
        tokio::time::timeout(Duration::from_millis(200), tracker.wait_idle())
            .await
            .expect("idle tracker must return immediately");
    }

    #[tokio::test]
    async fn guard_blocks_wait_idle_until_dropped() {
        let tracker = DrainTracker::new();
        let guard = tracker.enter();
        assert_eq!(tracker.active_count(), 1);

        let waiter_tracker = Arc::clone(&tracker);
        let waiter = tokio::spawn(async move {
            waiter_tracker.wait_idle().await;
        });

        assert!(
            tokio::time::timeout(Duration::from_millis(50), async {
                while !waiter.is_finished() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .is_err(),
            "wait_idle must block while a guard is held"
        );

        drop(guard);
        assert_eq!(tracker.active_count(), 0);
        tokio::time::timeout(Duration::from_millis(500), waiter)
            .await
            .expect("wait_idle must wake once guard drops")
            .expect("waiter task panicked");
    }

    #[tokio::test]
    async fn multiple_guards_wake_wait_idle_only_on_last_drop() {
        let tracker = DrainTracker::new();
        let g1 = tracker.enter();
        let g2 = tracker.enter();
        let g3 = tracker.enter();
        assert_eq!(tracker.active_count(), 3);

        let waiter_tracker = Arc::clone(&tracker);
        let waiter = tokio::spawn(async move {
            waiter_tracker.wait_idle().await;
        });

        drop(g1);
        assert_eq!(tracker.active_count(), 2);
        drop(g2);
        assert_eq!(tracker.active_count(), 1);

        assert!(
            tokio::time::timeout(Duration::from_millis(50), async {
                while !waiter.is_finished() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .is_err(),
            "wait_idle must stay blocked until the last guard drops"
        );

        drop(g3);
        assert_eq!(tracker.active_count(), 0);
        tokio::time::timeout(Duration::from_millis(500), waiter)
            .await
            .expect("wait_idle must wake once last guard drops")
            .expect("waiter task panicked");
    }
}
