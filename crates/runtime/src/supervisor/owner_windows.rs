//! Single-owner Job Object lifecycle for a spawned Windows runtime child.
//!
//! Graceful shutdown closes the parent write end of `--drain-handle`, waits up
//! to `grace` for clean exit, then terminates the Job Object and waits up to
//! `kill_after`.

use crate::process::{record_kill_target, record_signal};
use crate::supervisor::logs::{LogCollector, LogTail, read_pipe_into};
use open_compute_core::{ErrorCode, PlatformError};
use std::fs::File;
use std::io;
use std::os::windows::io::OwnedHandle;
use std::os::windows::process::ExitStatusExt;
use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, watch};
use win_custody::{Job, Process, WaitOutcome};

#[derive(Clone)]
struct OwnerEntry {
    id: u64,
    tx: mpsc::Sender<OwnerCmd>,
}

/// Cloned into the public supervisor so Drop can command owners without a snapshot PID.
#[derive(Clone, Default)]
pub(crate) struct OwnerRegistry {
    next_id: Arc<AtomicU64>,
    senders: Arc<std::sync::Mutex<Vec<OwnerEntry>>>,
}

impl OwnerRegistry {
    pub(crate) fn register(&self, tx: mpsc::Sender<OwnerCmd>) -> u64 {
        let id = self
            .next_id
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        let mut guard = self
            .senders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|entry| entry.tx.send(OwnerCmd::Ping).is_ok());
        guard.push(OwnerEntry { id, tx });
        id
    }

    pub(crate) fn unregister(&self, id: u64) {
        self.senders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|entry| entry.id != id);
    }

    pub(crate) fn kill_all(&self) {
        let senders: Vec<_> = self
            .senders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect();
        for entry in senders {
            let _ = entry.tx.send(OwnerCmd::Shutdown {
                grace: Duration::from_millis(0),
                kill_after: Duration::from_secs(2),
                ack: None,
            });
        }
    }

    /// Active owner registrations after pruning disconnected senders.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn active_count(&self) -> usize {
        let mut guard = self
            .senders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|entry| entry.tx.send(OwnerCmd::Ping).is_ok());
        guard.len()
    }
}

pub(crate) enum OwnerCmd {
    Ping,
    Shutdown {
        grace: Duration,
        kill_after: Duration,
        ack: Option<oneshot::Sender<OwnerCompletion>>,
    },
}

/// Outcome of the unique owner thread after the child is reaped.
#[derive(Clone, Debug)]
pub(crate) struct OwnerCompletion {
    pub status: Option<ExitStatus>,
    pub stdout: LogTail,
    pub stderr: LogTail,
    pub reader_failed: bool,
}

impl OwnerCompletion {
    pub(crate) fn exit_code(&self) -> Option<i32> {
        self.status.and_then(|s| s.code())
    }

    pub(crate) fn signal(&self) -> Option<i32> {
        None
    }
}

struct PendingWinChild {
    job: Option<Job>,
    process: Option<Process>,
    drain_write: Option<OwnedHandle>,
}

impl Drop for PendingWinChild {
    fn drop(&mut self) {
        drop(self.drain_write.take());
        if let Some(job) = self.job.take() {
            let _ = job.terminate(1);
            drop(job);
        }
        if let Some(process) = self.process.take() {
            let _ = process.wait(Some(Duration::from_secs(2)));
        }
    }
}

/// Handle to the unique owner thread that owns the Windows Job Object and drain pipe.
pub(crate) struct ChildHandle {
    pub pid: i32,
    pub pgid: i32,
    cmd_tx: mpsc::Sender<OwnerCmd>,
    owner: Option<JoinHandle<()>>,
    leader_alive: Arc<AtomicBool>,
    reaped: Arc<AtomicBool>,
    reaped_rx: watch::Receiver<bool>,
    completion: Arc<std::sync::Mutex<Option<OwnerCompletion>>>,
}

impl ChildHandle {
    pub(crate) fn start_windows(
        job: Job,
        process: Process,
        drain_write: Option<OwnedHandle>,
        pid: i32,
        stdout: Option<File>,
        stderr: Option<File>,
        stdout_log: LogCollector,
        stderr_log: LogCollector,
        registry: &OwnerRegistry,
    ) -> Result<Self, PlatformError> {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let leader_alive = Arc::new(AtomicBool::new(true));
        let reaped = Arc::new(AtomicBool::new(false));
        let (reaped_tx, reaped_rx) = watch::channel(false);
        let completion = Arc::new(std::sync::Mutex::new(None));
        let alive = leader_alive.clone();
        let reaped_flag = reaped.clone();
        let completion_slot = completion.clone();
        let registry_for_owner = registry.clone();
        let registry_id = registry.register(cmd_tx.clone());
        let builder = std::thread::Builder::new().name("oc-rt-win-owner".into());
        let mut pending = PendingWinChild {
            job: Some(job),
            process: Some(process),
            drain_write,
        };
        match builder.spawn(move || {
            let (Some(job), Some(process)) = (pending.job.take(), pending.process.take()) else {
                return;
            };
            let drain_write = pending.drain_write.take();
            owner_loop(OwnerState {
                job: Some(job),
                process,
                drain_write,
                pid,
                stdout,
                stderr,
                stdout_log,
                stderr_log,
                cmd_rx,
                leader_alive: alive,
                reaped: reaped_flag,
                reaped_tx,
                completion: completion_slot,
                registry: registry_for_owner,
                registry_id,
            });
        }) {
            Ok(owner) => Ok(Self {
                pid,
                pgid: pid,
                cmd_tx,
                owner: Some(owner),
                leader_alive,
                reaped,
                reaped_rx,
                completion,
            }),
            Err(_) => {
                registry.unregister(registry_id);
                Err(PlatformError::new(
                    ErrorCode::RuntimeInvalid,
                    "failed to start runtime process owner thread",
                ))
            }
        }
    }

    pub(crate) fn leader_alive(&self) -> bool {
        self.leader_alive.load(Ordering::SeqCst)
    }

    pub(crate) async fn wait_reaped(&self) {
        let mut receiver = self.reaped_rx.clone();
        if *receiver.borrow_and_update() {
            return;
        }
        let _ = receiver.wait_for(|reaped| *reaped).await;
    }

    pub(crate) async fn shutdown(
        mut self,
        grace: Duration,
        kill_after: Duration,
    ) -> OwnerCompletion {
        if self.finish_if_reaped().await {
            return self.take_completion();
        }
        let (ack, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(OwnerCmd::Shutdown {
                grace,
                kill_after,
                ack: Some(ack),
            })
            .is_err()
        {
            self.join_owner().await;
            return self.take_completion();
        }
        let from_ack = rx.await.ok();
        self.join_owner().await;
        from_ack.unwrap_or_else(|| self.take_completion())
    }

    pub(crate) fn shutdown_blocking(
        mut self,
        grace: Duration,
        kill_after: Duration,
    ) -> OwnerCompletion {
        let _ = self.cmd_tx.send(OwnerCmd::Shutdown {
            grace,
            kill_after,
            ack: None,
        });
        if let Some(handle) = self.owner.take() {
            let _ = handle.join();
        }
        self.take_completion()
    }

    fn take_completion(&self) -> OwnerCompletion {
        self.completion
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .unwrap_or(OwnerCompletion {
                status: None,
                stdout: LogTail::default(),
                stderr: LogTail::default(),
                reader_failed: false,
            })
    }

    async fn finish_if_reaped(&mut self) -> bool {
        if !self.reaped.load(Ordering::SeqCst) {
            return false;
        }
        self.join_owner().await;
        true
    }

    async fn join_owner(&mut self) {
        if let Some(handle) = self.owner.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
    }
}

impl Drop for ChildHandle {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(OwnerCmd::Shutdown {
            grace: Duration::from_millis(0),
            kill_after: Duration::from_secs(2),
            ack: None,
        });
        let _ = self.owner.take();
    }
}

struct OwnerState {
    job: Option<Job>,
    process: Process,
    drain_write: Option<OwnedHandle>,
    pid: i32,
    stdout: Option<File>,
    stderr: Option<File>,
    stdout_log: LogCollector,
    stderr_log: LogCollector,
    cmd_rx: mpsc::Receiver<OwnerCmd>,
    leader_alive: Arc<AtomicBool>,
    reaped: Arc<AtomicBool>,
    reaped_tx: watch::Sender<bool>,
    completion: Arc<std::sync::Mutex<Option<OwnerCompletion>>>,
    registry: OwnerRegistry,
    registry_id: u64,
}

fn owner_loop(mut state: OwnerState) {
    let stdout_thread = state.stdout.take().map(|pipe| {
        let collector = state.stdout_log.clone();
        std::thread::spawn(move || read_pipe_into(pipe, &collector))
    });
    let stderr_thread = state.stderr.take().map(|pipe| {
        let collector = state.stderr_log.clone();
        std::thread::spawn(move || read_pipe_into(pipe, &collector))
    });

    let mut status: Option<ExitStatus> = None;
    let mut done_ack: Option<oneshot::Sender<OwnerCompletion>> = None;
    let mut shutting_down = false;
    let mut sent_drain = false;
    let mut sent_kill = false;
    let mut drain_at: Option<Instant> = None;
    let mut kill_at: Option<Instant> = None;
    let mut grace = Duration::from_millis(0);
    let mut kill_after = Duration::from_secs(2);

    loop {
        if !shutting_down {
            match state.cmd_rx.recv_timeout(Duration::from_millis(10)) {
                Ok(OwnerCmd::Shutdown {
                    grace: g,
                    kill_after: k,
                    ack,
                }) => {
                    shutting_down = true;
                    grace = g;
                    kill_after = k;
                    done_ack = ack;
                }
                Ok(OwnerCmd::Ping) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    shutting_down = true;
                    grace = Duration::from_millis(0);
                    kill_after = Duration::from_secs(2);
                }
            }
        } else {
            while let Ok(cmd) = state.cmd_rx.try_recv() {
                if let OwnerCmd::Shutdown { ack, .. } = cmd
                    && let Some(ack) = ack
                {
                    done_ack = Some(ack);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        if status.is_none()
            && let Ok(Some(code)) = state.process.exit_code()
        {
            record_wait();
            status = Some(ExitStatus::from_raw(code));
            state.leader_alive.store(false, Ordering::SeqCst);
        }

        if shutting_down {
            let now = Instant::now();
            if status.is_none() {
                if !sent_drain {
                    // Closing parent write end of --drain-handle delivers ONE drain signal.
                    record_signal(state.pid, "TERM");
                    drop(state.drain_write.take());
                    sent_drain = true;
                    drain_at = Some(now);
                } else if !sent_kill
                    && drain_at.is_some_and(|t| now.saturating_duration_since(t) >= grace)
                {
                    record_kill_target(state.pid);
                    if let Some(job) = state.job.as_ref() {
                        let _ = job.terminate(1);
                    }
                    sent_kill = true;
                    kill_at = Some(now);
                }
                if sent_kill
                    && let Ok(WaitOutcome::Signaled | WaitOutcome::Abandoned) =
                        state.process.wait(Some(Duration::from_millis(10)))
                    && let Ok(Some(code)) = state.process.exit_code()
                {
                    record_wait();
                    status = Some(ExitStatus::from_raw(code));
                    state.leader_alive.store(false, Ordering::SeqCst);
                }
            }
            let kill_deadline_hit = sent_kill
                && kill_at.is_some_and(|t| now.saturating_duration_since(t) >= kill_after);
            if status.is_some() || kill_deadline_hit {
                // Terminate the Job Object to ensure no descendants remain alive.
                if let Some(job) = state.job.take() {
                    let _ = job.terminate(1);
                    drop(job);
                }
                if status.is_none()
                    && let Ok(WaitOutcome::Signaled | WaitOutcome::Abandoned) =
                        state.process.wait(Some(Duration::from_millis(200)))
                    && let Ok(Some(code)) = state.process.exit_code()
                {
                    record_wait();
                    status = Some(ExitStatus::from_raw(code));
                }
                let reader_failed = join_readers(stdout_thread, stderr_thread);
                let report = OwnerCompletion {
                    status,
                    stdout: state.stdout_log.snapshot(),
                    stderr: state.stderr_log.snapshot(),
                    reader_failed,
                };
                finish_owner(&state, report, done_ack.take());
                return;
            }
            continue;
        }

        if status.is_some() {
            // Leader exited unexpectedly; terminate any remaining job members immediately.
            drop(state.drain_write.take());
            if let Some(job) = state.job.take() {
                let _ = job.terminate(1);
                drop(job);
            }
            let reader_failed = join_readers(stdout_thread, stderr_thread);
            let report = OwnerCompletion {
                status,
                stdout: state.stdout_log.snapshot(),
                stderr: state.stderr_log.snapshot(),
                reader_failed,
            };
            finish_owner(&state, report, done_ack.take());
            return;
        }
    }
}

fn finish_owner(
    state: &OwnerState,
    report: OwnerCompletion,
    ack: Option<oneshot::Sender<OwnerCompletion>>,
) {
    *state
        .completion
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(report.clone());
    state.reaped.store(true, Ordering::SeqCst);
    let _ = state.reaped_tx.send(true);
    state.leader_alive.store(false, Ordering::SeqCst);
    state.registry.unregister(state.registry_id);
    if let Some(ack) = ack {
        let _ = ack.send(report);
    }
}

fn join_readers(
    stdout: Option<JoinHandle<io::Result<()>>>,
    stderr: Option<JoinHandle<io::Result<()>>>,
) -> bool {
    let mut failed = false;
    if let Some(t) = stdout {
        let result = t.join();
        let err = result.is_err() || result.ok().is_some_and(|r| r.is_err());
        record_reader_join(err);
        failed |= err;
    }
    if let Some(t) = stderr {
        let result = t.join();
        let err = result.is_err() || result.ok().is_some_and(|r| r.is_err());
        record_reader_join(err);
        failed |= err;
    }
    failed
}

#[cfg(any(test, feature = "test-support"))]
static WAIT_COUNT: AtomicU64 = AtomicU64::new(0);

#[cfg(any(test, feature = "test-support"))]
static READER_JOIN_ERRORS: AtomicU64 = AtomicU64::new(0);

fn record_wait() {
    #[cfg(any(test, feature = "test-support"))]
    WAIT_COUNT.fetch_add(1, Ordering::SeqCst);
}

fn record_reader_join(had_error: bool) {
    #[cfg(any(test, feature = "test-support"))]
    if had_error {
        READER_JOIN_ERRORS.fetch_add(1, Ordering::SeqCst);
    }
    let _ = had_error;
}

/// Number of process reaps performed by the owner.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn take_owner_wait_count() -> u64 {
    WAIT_COUNT.swap(0, Ordering::SeqCst)
}

/// Reader join failures retained by the owner (never discarded silently).
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn take_reader_join_errors() -> u64 {
    READER_JOIN_ERRORS.swap(0, Ordering::SeqCst)
}
