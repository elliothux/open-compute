use super::*;
use open_compute_core::config::WorkerStartupMode;
use std::sync::atomic::{AtomicUsize, Ordering};

fn counting_compiler(
    data: PathBuf,
    mode: &'static str,
    compiles: Arc<AtomicUsize>,
    fail_first_retryable: Arc<AtomicUsize>,
) -> FnCompiler<
    impl Fn(
        StartupId,
    ) -> Pin<
        Box<dyn Future<Output = Result<CompiledConfig, open_compute_core::PlatformError>> + Send>,
    >,
> {
    FnCompiler(move |id: StartupId| {
        let data = data.clone();
        let compiles = compiles.clone();
        let fail_first_retryable = fail_first_retryable.clone();
        Box::pin(async move {
            compiles.fetch_add(1, Ordering::SeqCst);
            let remaining = fail_first_retryable.load(Ordering::SeqCst);
            if remaining > 0
                && fail_first_retryable
                    .compare_exchange(remaining, remaining - 1, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                return Err(open_compute_core::PlatformError::new(
                    ErrorCode::RuntimeExitedBeforeReady,
                    "simulated retryable lazy startup failure",
                ));
            }
            let body = serde_json::json!({
                "mode": mode,
                "socket": data.join("ingress.sock").display().to_string(),
            });
            let digest = id.to_string().replace('-', "");
            CompiledConfig::from_bytes_for_test(&data, &digest, &serde_json::to_vec(&body).unwrap())
        })
            as Pin<
                Box<
                    dyn Future<Output = Result<CompiledConfig, open_compute_core::PlatformError>>
                        + Send,
                >,
            >
    })
}

pub(super) async fn dormant_coalesces_concurrent_first_requests() {
    let dir = TempDir::new_in("/tmp").unwrap();
    let runtime = verified(dir.path()).await;
    let data = dir.path().join("d");
    fs::create_dir(&data).unwrap();
    let compiles = Arc::new(AtomicUsize::new(0));
    let cfg = RuntimeConfig {
        startup_mode: WorkerStartupMode::Lazy,
        ..small_cfg()
    };
    let sup = Arc::new(WorkerdSupervisor::new(
        WorkerdSupervisorOptions {
            runtime,
            compiler: counting_compiler(
                data,
                "ready",
                compiles.clone(),
                Arc::new(AtomicUsize::new(0)),
            ),
            config: cfg,
            clock: Arc::new(DeterministicClock::new(UNIX_EPOCH)),
            jitter: Arc::new(SequenceJitter::new(vec![0])),
            lease_path: None,
        },
        Vec::new(),
        Vec::new(),
    ));

    sup.mark_dormant();
    let dormant = wait_state(&sup, SupervisorState::Dormant).await;
    assert_eq!(dormant.reason, ReadinessReason::Ready);
    assert_eq!(dormant.pid, None);
    assert_eq!(compiles.load(Ordering::SeqCst), 0);

    // Fire 8 concurrent first requests and assert single-flight coalescing onto one spawn.
    let mut handles = Vec::new();
    for _ in 0..8 {
        let sup = sup.clone();
        handles.push(tokio::spawn(async move {
            sup.ensure_started(Duration::from_secs(5)).await
        }));
    }

    let mut startup_ids = Vec::new();
    let mut endpoints = Vec::new();
    for handle in handles {
        let endpoint = handle.await.unwrap().expect("coalesced wake succeeds");
        startup_ids.push(endpoint.startup_id.expect("running startup_id"));
        endpoints.push(endpoint);
    }

    assert_eq!(compiles.load(Ordering::SeqCst), 1, "must spawn only once");
    let first_id = startup_ids[0];
    assert!(
        startup_ids.iter().all(|id| *id == first_id),
        "all coalesced callers must observe the same generation"
    );
    assert_eq!(sup.active_work_count(), 8);
    let running = sup.snapshot();
    assert_eq!(running.state, SupervisorState::Running);
    let pid = running.pid.expect("running child pid");
    assert!(pid_alive(pid));

    drop(endpoints);
    assert_eq!(sup.active_work_count(), 0);
    sup.shutdown().await;
    assert_reaped(Some(pid)).unwrap();
}

pub(super) async fn lazy_idle_shutdown_respects_active_work_and_wakes_again() {
    let dir = TempDir::new_in("/tmp").unwrap();
    let runtime = verified(dir.path()).await;
    let data = dir.path().join("d");
    fs::create_dir(&data).unwrap();
    let compiles = Arc::new(AtomicUsize::new(0));
    let clock = Arc::new(DeterministicClock::new(UNIX_EPOCH));
    let cfg = RuntimeConfig {
        startup_mode: WorkerStartupMode::Lazy,
        idle_shutdown_ms: Some(200),
        ..small_cfg()
    };
    let sup = WorkerdSupervisor::new(
        WorkerdSupervisorOptions {
            runtime,
            compiler: counting_compiler(
                data,
                "ready",
                compiles.clone(),
                Arc::new(AtomicUsize::new(0)),
            ),
            config: cfg,
            clock: clock.clone(),
            jitter: Arc::new(SequenceJitter::new(vec![0])),
            lease_path: None,
        },
        Vec::new(),
        Vec::new(),
    );

    sup.mark_dormant();
    wait_state(&sup, SupervisorState::Dormant).await;

    // Wake and hold an active work guard across well past idle_shutdown_ms.
    let endpoint1 = sup.ensure_started(Duration::from_secs(5)).await.unwrap();
    let first_id = endpoint1.startup_id.expect("first startup_id");
    let first_pid = sup.snapshot().pid.expect("first pid");
    assert!(pid_alive(first_pid));

    clock.advance(Duration::from_millis(500));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        sup.snapshot().state,
        SupervisorState::Running,
        "must not idle-shutdown while an ActiveWorkGuard is held"
    );
    assert_eq!(sup.snapshot().pid, Some(first_pid));

    // Drop the last guard and advance clock past idle_shutdown_ms -> returns to Dormant.
    drop(endpoint1);
    tokio::time::sleep(Duration::from_millis(60)).await;
    clock.advance(Duration::from_millis(250));
    let dormant_again = wait_state(&sup, SupervisorState::Dormant).await;
    assert_eq!(dormant_again.reason, ReadinessReason::Ready);
    assert_eq!(dormant_again.pid, None);
    assert_reaped(Some(first_pid)).unwrap();

    // Next request wakes a fresh generation cleanly.
    let endpoint2 = sup.ensure_started(Duration::from_secs(5)).await.unwrap();
    let second_id = endpoint2.startup_id.expect("second startup_id");
    let second_pid = sup.snapshot().pid.expect("second pid");
    assert_ne!(second_id, first_id);
    assert!(pid_alive(second_pid));
    assert_eq!(compiles.load(Ordering::SeqCst), 2);

    drop(endpoint2);
    sup.shutdown().await;
    assert_reaped(Some(second_pid)).unwrap();
}

pub(super) async fn lazy_first_request_failure_returns_unavailable_and_preserves_budget() {
    let dir = TempDir::new_in("/tmp").unwrap();
    let runtime = verified(dir.path()).await;
    let data = dir.path().join("d");
    fs::create_dir(&data).unwrap();

    // Case 1: transient retryable failure fails first-request callers deterministically
    // without wedging the supervisor, which recovers after backoff.
    let compiles = Arc::new(AtomicUsize::new(0));
    let cfg = RuntimeConfig {
        startup_mode: WorkerStartupMode::Lazy,
        restart_budget: 2,
        restart_backoff_initial_ms: 10,
        restart_backoff_max_ms: 20,
        ..small_cfg()
    };
    let sup = Arc::new(WorkerdSupervisor::new(
        WorkerdSupervisorOptions {
            runtime: runtime.clone(),
            compiler: counting_compiler(
                data.clone(),
                "ready",
                compiles.clone(),
                Arc::new(AtomicUsize::new(1)),
            ),
            config: cfg.clone(),
            clock: Arc::new(open_compute_core::SystemClock),
            jitter: Arc::new(SequenceJitter::new(vec![0])),
            lease_path: None,
        },
        Vec::new(),
        Vec::new(),
    ));
    sup.mark_dormant();
    wait_state(&sup, SupervisorState::Dormant).await;

    let err = sup
        .ensure_started(Duration::from_secs(5))
        .await
        .expect_err("first request must fail deterministically");
    assert_eq!(err.code(), ErrorCode::RuntimeUnavailable);

    // Backoff automatically recovers instead of wedging.
    let running = wait_state(&sup, SupervisorState::Running).await;
    assert!(running.pid.is_some());
    let endpoint = sup.ensure_started(Duration::from_secs(5)).await.unwrap();
    assert_eq!(endpoint.startup_id, running.startup_id);
    drop(endpoint);
    sup.shutdown().await;

    // Case 2: repeated failures exhaust RestartBudget and quarantine in Failed state.
    let compiles_exhaust = Arc::new(AtomicUsize::new(0));
    let sup2 = WorkerdSupervisor::new(
        WorkerdSupervisorOptions {
            runtime,
            compiler: counting_compiler(
                data,
                "ready",
                compiles_exhaust.clone(),
                Arc::new(AtomicUsize::new(10)),
            ),
            config: cfg,
            clock: Arc::new(open_compute_core::SystemClock),
            jitter: Arc::new(SequenceJitter::new(vec![0])),
            lease_path: None,
        },
        Vec::new(),
        Vec::new(),
    );
    sup2.mark_dormant();
    wait_state(&sup2, SupervisorState::Dormant).await;

    let first_err = sup2
        .ensure_started(Duration::from_secs(5))
        .await
        .unwrap_err();
    assert_eq!(first_err.code(), ErrorCode::RuntimeUnavailable);
    let failed = wait_state(&sup2, SupervisorState::Failed).await;
    assert_eq!(failed.reason, ReadinessReason::RuntimeInvalid);
    assert_eq!(compiles_exhaust.load(Ordering::SeqCst), 2);

    // Subsequent ensure_started in Failed state returns deterministic RuntimeUnavailable
    // without spawning beyond RestartBudget.
    let quarantined_err = sup2
        .ensure_started(Duration::from_secs(1))
        .await
        .unwrap_err();
    assert_eq!(quarantined_err.code(), ErrorCode::RuntimeUnavailable);
    assert_eq!(compiles_exhaust.load(Ordering::SeqCst), 2);
    sup2.shutdown().await;
}
