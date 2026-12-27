//! Reference-counted in-flight work tracker for bounded graceful draining.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use tokio::sync::Notify;

const SEALED_BIT: usize = 1usize << (usize::BITS - 1);
const COUNT_MASK: usize = !SEALED_BIT;

/// Tracks active work items so graceful shutdown and lazy idle shutdown stay race-free.
#[derive(Debug, Default)]
pub(crate) struct DrainTracker {
    active: AtomicUsize,
    workload_active: AtomicUsize,
    activity_seq: AtomicU64,
    idle: Notify,
}

/// RAII guard keeping graceful drain and lazy idle shutdown open until dropped.
#[derive(Debug)]
pub struct ActiveWorkGuard {
    tracker: Arc<DrainTracker>,
    bump_activity: bool,
}

impl DrainTracker {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn enter(self: &Arc<Self>) -> ActiveWorkGuard {
        self.active.fetch_add(1, Ordering::AcqRel);
        self.workload_active.fetch_add(1, Ordering::AcqRel);
        self.activity_seq.fetch_add(1, Ordering::Release);
        ActiveWorkGuard {
            tracker: Arc::clone(self),
            bump_activity: true,
        }
    }

    /// Acquire a guard only if the tracker is not sealed for idle teardown.
    pub(crate) fn try_enter(self: &Arc<Self>) -> Option<ActiveWorkGuard> {
        self.try_enter_with_mode(true)
    }

    /// Acquire a teardown-preventing maintenance guard without resetting idle activity.
    pub(crate) fn try_enter_maintenance(self: &Arc<Self>) -> Option<ActiveWorkGuard> {
        self.try_enter_with_mode(false)
    }

    fn try_enter_with_mode(self: &Arc<Self>, bump_activity: bool) -> Option<ActiveWorkGuard> {
        let mut current = self.active.load(Ordering::Acquire);
        loop {
            if (current & SEALED_BIT) != 0 {
                return None;
            }
            let next = current.checked_add(1)?;
            if (next & SEALED_BIT) != 0 {
                return None;
            }
            match self.active.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    if bump_activity {
                        self.workload_active.fetch_add(1, Ordering::AcqRel);
                        self.activity_seq.fetch_add(1, Ordering::Release);
                    }
                    return Some(ActiveWorkGuard {
                        tracker: Arc::clone(self),
                        bump_activity,
                    });
                }
                Err(observed) => current = observed,
            }
        }
    }

    /// Atomically seal fast-path entries only when zero work guards are active.
    pub(crate) fn try_seal_if_idle(&self) -> bool {
        self.active
            .compare_exchange(0, SEALED_BIT, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Re-open fast-path entries after idle teardown completes or aborts.
    pub(crate) fn unseal(&self) {
        self.active.fetch_and(!SEALED_BIT, Ordering::AcqRel);
    }

    pub(crate) fn activity_seq(&self) -> u64 {
        self.activity_seq.load(Ordering::Acquire)
    }

    pub(crate) async fn wait_idle(&self) {
        loop {
            if (self.active.load(Ordering::Acquire) & COUNT_MASK) == 0 {
                return;
            }
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if (self.active.load(Ordering::Acquire) & COUNT_MASK) == 0 {
                return;
            }
            notified.await;
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn active_count(&self) -> usize {
        self.active.load(Ordering::Acquire) & COUNT_MASK
    }

    pub(crate) fn workload_active_count(&self) -> usize {
        self.workload_active.load(Ordering::Acquire)
    }
}

impl Drop for ActiveWorkGuard {
    fn drop(&mut self) {
        if self.bump_activity {
            self.tracker.workload_active.fetch_sub(1, Ordering::AcqRel);
            self.tracker.activity_seq.fetch_add(1, Ordering::Release);
        }
        let prev = self.tracker.active.fetch_sub(1, Ordering::AcqRel);
        if (prev & COUNT_MASK) == 1 {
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

    #[test]
    fn seal_if_idle_blocks_fast_path_only_when_empty_and_bumps_activity_seq() {
        let tracker = DrainTracker::new();
        assert_eq!(tracker.activity_seq(), 0);

        let guard = tracker.try_enter().expect("unsealed tracker admits guard");
        assert!(tracker.activity_seq() >= 1);
        assert!(
            !tracker.try_seal_if_idle(),
            "active guard must block idle seal"
        );

        let before_drop = tracker.activity_seq();
        drop(guard);
        assert!(tracker.activity_seq() > before_drop);

        assert!(tracker.try_seal_if_idle(), "idle tracker must seal");
        assert!(
            tracker.try_enter().is_none(),
            "sealed tracker must reject fast-path entries"
        );
        tracker.unseal();
        let reopened = tracker
            .try_enter()
            .expect("unsealed tracker must accept entries again");
        drop(reopened);
    }

    #[test]
    fn maintenance_guard_blocks_idle_seal_without_bumping_workload_activity() {
        let tracker = DrainTracker::new();
        let initial_seq = tracker.activity_seq();
        let maint = tracker
            .try_enter_maintenance()
            .expect("unsealed tracker admits maintenance guard");
        assert_eq!(tracker.active_count(), 1);
        assert_eq!(tracker.workload_active_count(), 0);
        assert_eq!(tracker.activity_seq(), initial_seq);
        assert!(
            !tracker.try_seal_if_idle(),
            "maintenance guard must block concurrent teardown"
        );
        drop(maint);
        assert_eq!(tracker.active_count(), 0);
        assert_eq!(tracker.activity_seq(), initial_seq);
        assert!(tracker.try_seal_if_idle());
        assert!(tracker.try_enter_maintenance().is_none());
    }
}
