use super::*;
use open_compute_core::DeterministicSchedulerClock;
use open_compute_storage::scheduler::SchedulerWakeSignal;

#[tokio::test]
async fn saturated_dispatch_waits_for_completion_without_delaying_maintenance() {
    let clock = Arc::new(DeterministicSchedulerClock::new(10_000));
    let wake = WakeCoordinator::new(
        Arc::new(SchedulerWakeSignal::default()),
        clock.clone(),
        Duration::from_secs(60),
    );
    let now = clock.monotonic_now();
    let mut input = DeadlineInputs {
        repair_deadline: now + Duration::from_secs(30),
        now_ms: 10_000,
        next_due_at_ms: [Some(9_000), Some(9_000), None, Some(9_000), Some(9_000)],
        runnable: [true; SchedulerKind::ALL.len()],
        retry_at: [None; SchedulerKind::ALL.len()],
    };
    let mut admission = AdmissionTracker::new(1, [1; SchedulerKind::ALL.len()]);
    assert!(admission.reserve(SchedulerKind::Queue, 1));
    let deadlines = SchedulerService::deadlines(&wake, &input, &admission);
    let waiter = tokio::spawn({
        let wake = wake.clone();
        let observed = wake.generation();
        async move { wake.wait(observed, &deadlines).await }
    });
    tokio::task::yield_now().await;
    assert_eq!(clock.pending_timer_count(), 1);
    assert!(!waiter.is_finished());
    // Completion frees admission and immediately makes overdue dispatch actionable.
    admission.release(SchedulerKind::Queue, 1);
    let deadlines = SchedulerService::deadlines(&wake, &input, &admission);
    assert_eq!(
        wake.wait(wake.generation(), &deadlines).await,
        WakeReason::Due
    );
    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());

    // A full pool does not suppress another pool that still has global admission.
    admission = AdmissionTracker::new(2, [1; SchedulerKind::ALL.len()]);
    assert!(admission.reserve(SchedulerKind::Queue, 1));
    input.next_due_at_ms = [None, Some(9_000), None, None, None];
    assert!(
        SchedulerService::deadlines(&wake, &input, &admission)
            .iter()
            .all(|deadline| deadline.at > now)
    );
    input.next_due_at_ms[0] = Some(9_000);
    let deadlines = SchedulerService::deadlines(&wake, &input, &admission);
    assert_eq!(
        wake.wait(wake.generation(), &deadlines).await,
        WakeReason::Due
    );

    // Retention, future lease/DLQ timers, retry and repair do not need a dispatch slot.
    assert!(admission.reserve(SchedulerKind::Alarm, 1));
    input.next_due_at_ms = [None, Some(10_010), Some(9_000), None, None];
    input.retry_at[SchedulerKind::Queue.index()] = Some(now + Duration::from_millis(5));
    let deadlines = SchedulerService::deadlines(&wake, &input, &admission);
    assert_eq!(
        wake.wait(wake.generation(), &deadlines).await,
        WakeReason::Due
    );
    assert!(deadlines.iter().any(|deadline| {
        deadline.reason == WakeReason::Due && deadline.at == now + Duration::from_millis(10)
    }));
    assert!(deadlines.iter().any(|deadline| {
        deadline.reason == WakeReason::Backoff && deadline.at == now + Duration::from_millis(5)
    }));
    assert!(deadlines.iter().any(|deadline| {
        deadline.reason == WakeReason::Repair && deadline.at == input.repair_deadline
    }));
}

#[tokio::test]
async fn deadlines_include_alarm_and_cron_backoff_timers() {
    let clock = Arc::new(DeterministicSchedulerClock::new(10_000));
    let wake = WakeCoordinator::new(
        Arc::new(SchedulerWakeSignal::default()),
        clock.clone(),
        Duration::from_secs(60),
    );
    let now = clock.monotonic_now();
    let alarm_retry = now + Duration::from_millis(15);
    let cron_retry = now + Duration::from_millis(25);
    let queue_retry = now + Duration::from_millis(35);
    let workflow_retry = now + Duration::from_millis(45);
    let input = DeadlineInputs {
        repair_deadline: now + Duration::from_secs(30),
        now_ms: 10_000,
        next_due_at_ms: [None; 5],
        runnable: [false; SchedulerKind::ALL.len()],
        retry_at: [
            Some(alarm_retry),
            Some(queue_retry),
            Some(cron_retry),
            Some(workflow_retry),
        ],
    };
    let admission = AdmissionTracker::new(4, [1; SchedulerKind::ALL.len()]);
    let deadlines = SchedulerService::deadlines(&wake, &input, &admission);
    for expected in [alarm_retry, queue_retry, cron_retry, workflow_retry] {
        assert!(
            deadlines
                .iter()
                .any(|d| d.reason == WakeReason::Backoff && d.at == expected),
            "missing backoff deadline {expected:?}"
        );
    }
}

fn seed_alarm(store: &SchedulerStore, due_at_ms: i64) {
    use open_compute_core::{
        DURABLE_OBJECT_ID_BYTES, DURABLE_OBJECT_NAMESPACE_PREFIX_BYTES,
        durable_object_namespace_prefix,
    };
    let namespace = ResourceId::generate();
    let mut object_bytes = [7; DURABLE_OBJECT_ID_BYTES];
    object_bytes[..DURABLE_OBJECT_NAMESPACE_PREFIX_BYTES]
        .copy_from_slice(&durable_object_namespace_prefix(namespace));
    let object_id = DurableObjectId::for_namespace(object_bytes, namespace).unwrap();
    store
        .upsert_alarm(
            &open_compute_storage::scheduler::AlarmProjection {
                namespace_resource_id: namespace,
                object_id,
                object_generation: 1,
                row_token: "runner-alarm-token-01".to_owned(),
                due_at_ms,
                target_version_id: VersionId::generate(),
                execution_generation: 1,
                retry_count: 0,
            },
            due_at_ms,
        )
        .unwrap();
}

fn seed_queue_message(
    store: &SchedulerStore,
    instance_id: InstanceId,
    now_ms: i64,
    with_consumer: bool,
) -> open_compute_storage::queues::QueueConfig {
    let queue_id = QueueId::generate();
    let queue_config = open_compute_storage::queues::QueueConfig::default();
    store
        .create_queue_projection(&open_compute_storage::scheduler::QueueProjection {
            queue_id,
            instance_id,
            lifecycle_generation: 1,
            config_generation: 1,
            config: queue_config,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        })
        .unwrap();
    if with_consumer {
        store
            .insert_queue_consumer(&open_compute_storage::scheduler::NewQueueConsumer {
                consumer_id: QueueConsumerId::generate(),
                queue_id,
                consumer_generation: 1,
                version_id: VersionId::generate(),
                worker_id: WorkerId::generate(),
                execution_generation: 1,
                entrypoint: None,
                config: open_compute_storage::queue_consumers::QueueConsumerConfig::default(),
                dead_letter_queue: None,
                descriptor_sha256: [3; 32],
                updated_at_ms: now_ms,
            })
            .unwrap();
    }
    store
        .enqueue_queue(
            &open_compute_storage::scheduler::QueueEnqueueRequest {
                queue_id,
                request_id: uuid::Uuid::now_v7(),
                output_gate: false,
                lifecycle_generation: 1,
                config_generation: 1,
                batch_delay_seconds: None,
                messages: vec![open_compute_storage::scheduler::QueueMessageInput {
                    content_type: open_compute_storage::scheduler::QueueContentType::Text,
                    body: b"msg".to_vec(),
                    delay_seconds: None,
                }],
            },
            now_ms,
        )
        .unwrap();
    queue_config
}

fn seed_cron(store: &SchedulerStore, instance_id: InstanceId, fire_at_ms: i64) {
    store
        .insert_cron_schedule(&open_compute_storage::scheduler::NewCronSchedule {
            activation_id: CronActivationId::generate(),
            instance_id,
            worker_id: WorkerId::generate(),
            version_id: VersionId::generate(),
            execution_generation: 1,
            expression: "* * * * *".to_owned(),
            expression_sha256: [4; 32],
            parser_version: 1,
            next_fire_at_ms: fire_at_ms,
            updated_at_ms: fire_at_ms,
        })
        .unwrap();
}

fn seed_workflow(f: &crate::workflow_http::tests::Fixture, now_ms: i64) {
    let repo = open_compute_storage::workflows::WorkflowRepository::new(f.storage.db());
    let def = repo.create_definition(f.account, "runner-wf", 0).unwrap();
    let ver = repo
        .stage_version(f.account, def.id, f.version, "Flow", 1)
        .unwrap();
    repo.finish_version(f.account, ver.target.workflow_version_id, true, 2)
        .unwrap();
    let config = open_compute_core::WorkflowsConfig::default();
    let controller =
        open_compute_workers::WorkflowController::new(&f.storage, &f.scheduler, &config);
    controller
        .create(
            f.account,
            def.id,
            open_compute_core::WorkflowOperationId::generate(),
            Some("wf-item"),
            open_compute_workers::WorkflowCreateInput {
                payload_base64: "T0NEVgECAA==",
                retention: None,
                schedule: None,
            },
            now_ms,
        )
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_handles_disabled_pools_circuit_open_and_repair_errors() {
    let f = crate::workflow_http::tests::fixture();
    let control_db = f._temp.path().join("data/control.sqlite");
    let conn = rusqlite::Connection::open(&control_db).unwrap();
    conn.execute_batch("DROP TABLE do_alarm_repair;").unwrap();
    drop(conn);

    let clock = Arc::new(DeterministicSchedulerClock::new(10_000));
    let mut config = SchedulerConfig::default();
    config.pools.alarm.enabled = false;
    config.pools.queue.enabled = false;
    config.pools.cron.enabled = false;
    config.pools.workflow.enabled = false;
    let service = Arc::new(SchedulerService::new(
        f.scheduler.clone(),
        f.storage.clone(),
        WorkerdTransport::new(Arc::new(Mutex::new(None))),
        config,
        open_compute_core::WorkflowsConfig::default(),
        clock.clone(),
    ));
    service.set_workflow_pool_state(SchedulerPoolState::CircuitOpen);

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let task = tokio::spawn(service.clone().run(shutdown_rx));
    tokio::time::timeout(Duration::from_secs(5), async {
        while clock.pending_timer_count() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(service.alarm_pool_state(), SchedulerPoolState::Disabled);
    assert_eq!(service.queue_pool_state(), SchedulerPoolState::Disabled);
    assert_eq!(service.cron_pool_state(), SchedulerPoolState::Disabled);
    assert_eq!(service.workflow_pool_state(), SchedulerPoolState::Disabled);
    shutdown_tx.send(true).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_backs_off_queue_maintenance_on_transient_failure() {
    let f = crate::workflow_http::tests::fixture();
    let qcfg = seed_queue_message(&f.scheduler, f.account, 1_000, false);
    let expired_ms = 1_000 + i64::from(qcfg.retention_seconds) * 1_000 + 5_000;
    let sched_db = f.storage.data_dir().ensure_scheduler_db().unwrap();
    let conn = rusqlite::Connection::open(&sched_db).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_queue_delete BEFORE DELETE ON queue_messages
         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .unwrap();
    drop(conn);

    let clock = Arc::new(DeterministicSchedulerClock::new(expired_ms));
    let service = Arc::new(SchedulerService::new(
        f.scheduler.clone(),
        f.storage.clone(),
        WorkerdTransport::new(Arc::new(Mutex::new(None))),
        SchedulerConfig::default(),
        open_compute_core::WorkflowsConfig::default(),
        clock.clone(),
    ));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let task = tokio::spawn(service.clone().run(shutdown_rx));
    tokio::time::timeout(Duration::from_secs(5), async {
        while clock.pending_timer_count() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_ne!(service.queue_pool_state(), SchedulerPoolState::Ready);
    shutdown_tx.send(true).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatch_selected_handles_admission_failure_and_claim_backoff() {
    let f = crate::workflow_http::tests::fixture();
    let now_ms = 60_010;
    seed_alarm(&f.scheduler, now_ms - 10);
    seed_queue_message(&f.scheduler, f.account, now_ms - 10_000, true);
    seed_cron(&f.scheduler, f.account, 60_000);
    seed_workflow(&f, now_ms - 10);

    let clock = Arc::new(DeterministicSchedulerClock::new(now_ms));
    #[cfg(unix)]
    let transport = WorkerdTransport::for_test_endpoint(&f._temp.path().join("runtime.sock"));
    #[cfg(not(unix))]
    let transport = WorkerdTransport::new(Arc::new(Mutex::new(None)));
    let service = Arc::new(SchedulerService::new(
        f.scheduler.clone(),
        f.storage.clone(),
        transport,
        SchedulerConfig::default(),
        open_compute_core::WorkflowsConfig::default(),
        clock,
    ));

    // Admission reserve failure for each of the four pools (Workflow requires Unix test endpoint).
    for kind in SchedulerKind::ALL {
        #[cfg(not(unix))]
        if kind == SchedulerKind::Workflow {
            continue;
        }
        let mut admission = AdmissionTracker::new(0, [0; SchedulerKind::ALL.len()]);
        let mut selector = FairSelector::new([1; SchedulerKind::ALL.len()]);
        let mut backoff =
            InfrastructureBackoff::new(1, Duration::from_millis(25), Duration::from_secs(5));
        let mut pools = [PoolRuntime::ready(); SchedulerKind::ALL.len()];
        let [p0, p1, p2, p3] = &mut pools;
        let mut dispatches = JoinSet::new();
        let mut dispatch_kinds = std::collections::HashMap::new();
        let err = service
            .dispatch_selected(DispatchCycle {
                selected: &[kind],
                claim_batches: [1; SchedulerKind::ALL.len()],
                admission: &mut admission,
                selector: &mut selector,
                backoff: &mut backoff,
                pools: [p0, p1, p2, p3],
                dispatches: &mut dispatches,
                dispatch_kinds: &mut dispatch_kinds,
            })
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::SchedulerUnavailable);
    }

    // Transient claim errors enter bounded backoff for alarm, queue, and cron pools.
    let sched_db = f.storage.data_dir().ensure_scheduler_db().unwrap();
    let conn = rusqlite::Connection::open(&sched_db).unwrap();
    conn.execute_batch(
        "DROP TABLE scheduled_jobs; DROP TABLE queue_messages; DROP TABLE cron_runs;",
    )
    .unwrap();
    drop(conn);

    let mut admission = AdmissionTracker::new(4, [1; SchedulerKind::ALL.len()]);
    let mut selector = FairSelector::new([1; SchedulerKind::ALL.len()]);
    let mut backoff =
        InfrastructureBackoff::new(1, Duration::from_millis(25), Duration::from_secs(5));
    let mut pools = [PoolRuntime::ready(); SchedulerKind::ALL.len()];
    let [p0, p1, p2, p3] = &mut pools;
    let mut dispatches = JoinSet::new();
    let mut dispatch_kinds = std::collections::HashMap::new();
    service
        .dispatch_selected(DispatchCycle {
            selected: &[
                SchedulerKind::Alarm,
                SchedulerKind::Queue,
                SchedulerKind::Cron,
            ],
            claim_batches: [1; SchedulerKind::ALL.len()],
            admission: &mut admission,
            selector: &mut selector,
            backoff: &mut backoff,
            pools: [p0, p1, p2, p3],
            dispatches: &mut dispatches,
            dispatch_kinds: &mut dispatch_kinds,
        })
        .await
        .unwrap();
    assert!(p0.retry_at().is_some());
    assert!(p1.retry_at().is_some());
    assert!(p2.retry_at().is_some());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poll_once_dispatches_ready_workflow_run() {
    let f = crate::workflow_http::tests::fixture();
    let now_ms = 10_000;
    seed_workflow(&f, now_ms - 10);
    let clock = Arc::new(DeterministicSchedulerClock::new(now_ms));
    let mut config = SchedulerConfig::default();
    config.pools.alarm.enabled = false;
    config.pools.queue.enabled = false;
    config.pools.cron.enabled = false;
    let service = Arc::new(SchedulerService::new(
        f.scheduler.clone(),
        f.storage.clone(),
        WorkerdTransport::for_test_endpoint(&f._temp.path().join("runtime.sock")),
        config,
        open_compute_core::WorkflowsConfig::default(),
        clock,
    ));
    let dispatched = service.poll_once().await.unwrap();
    assert_eq!(dispatched, 1);
}
