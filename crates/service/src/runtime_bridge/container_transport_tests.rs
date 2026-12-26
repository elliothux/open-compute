use super::*;

#[tokio::test]
async fn container_start_control_is_private_closed_and_bounded() {
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tracing::instrument::WithSubscriber as _;

    let directory = tempfile::TempDir::new().unwrap();
    let log_path = directory.path().join("dispatch.log");
    let log_file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&log_path)
        .unwrap();
    let subscriber = tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .json()
            .without_time()
            .with_target(false)
            .with_current_span(false)
            .with_span_list(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(Arc::new(log_file))
            .finish(),
    );

    let namespace = open_compute_core::ResourceId::generate();
    let mut object_bytes = [7; 32];
    object_bytes[..8].copy_from_slice(&open_compute_core::durable_object_namespace_prefix(
        namespace,
    ));
    let object =
        open_compute_core::DurableObjectId::for_namespace(object_bytes, namespace).unwrap();
    let expected = serde_json::json!({
        "namespaceResourceId": namespace,
        "objectId": object,
        "objectGeneration": 3,
    });
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let listener_dir = tempfile::tempdir_in("/tmp").unwrap();
    let listener_path = listener_dir.path().join("runtime.sock");
    let listener = tokio::net::UnixListener::bind(&listener_path).unwrap();
    let port = listener_path.clone();

    let app = Router::new().fallback(move |request: Request| {
        let expected = expected.clone();
        let calls = calls.clone();
        async move {
            assert_eq!(request.method(), Method::POST);
            assert_eq!(request.uri().path(), "/internal/container-start");
            let bytes = to_bytes(request.into_body(), 4096).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
                expected
            );
            match calls.fetch_add(1, Ordering::SeqCst) {
                0 => "{\"started\":true}".into_response(),
                1 => "{\"started\":false}".into_response(),
                2 => "{\"started\":true,\"untrusted\":1}".into_response(),
                3 => "invalid".into_response(),
                4 => vec![b'x'; 4097].into_response(),
                5 => (
                    StatusCode::UNAUTHORIZED,
                    [(ERROR_HEADER, "DO_VERSION_STALE")],
                )
                    .into_response(),
                6 => (
                    StatusCode::UNAUTHORIZED,
                    [(ERROR_HEADER, "untrusted-header-value")],
                )
                    .into_response(),
                _ => StatusCode::BAD_GATEWAY.into_response(),
            }
        }
    });
    let (shutdown, receiver) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = receiver.await;
            })
            .await
            .unwrap();
    });
    let transport = WorkerdTransport::for_test_endpoint(&port);
    transport
        .start_container(namespace, object, 3)
        .await
        .unwrap();

    for _ in 0..7 {
        let error = transport
            .start_container(namespace, object, 3)
            .with_subscriber(subscriber.clone())
            .await
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::RuntimeUnavailable);
        assert!(!error.to_string().contains("untrusted"));
    }
    assert_eq!(observed.load(Ordering::SeqCst), 8);
    let inactive = WorkerdTransport::new(Arc::new(Mutex::new(None)));
    assert!(
        inactive
            .start_container(namespace, object, 3)
            .with_subscriber(subscriber.clone())
            .await
            .is_err()
    );
    assert_eq!(observed.load(Ordering::SeqCst), 8);
    let log = std::fs::read_to_string(&log_path).unwrap();
    let diagnostics: Vec<serde_json::Value> = log
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|event| event["fields"]["message"] == "Controlled native DO dispatch rejection")
        .map(|event| event["fields"].clone())
        .collect();
    assert_eq!(diagnostics.len(), 3);
    assert_eq!(diagnostics[0]["code"], "DO_VERSION_STALE");
    assert_eq!(diagnostics[0]["status"], 401);
    assert_eq!(diagnostics[1]["code"], "UNRECOGNIZED_CODE");
    assert_eq!(diagnostics[2]["code"], "UNRECOGNIZED_CODE");
    assert_eq!(diagnostics[2]["status"], 502);
    assert!(!log.contains("untrusted-header-value"));
    drop(transport);
    shutdown.send(()).unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn rotate_generation_and_recovery_fail_closed_without_supervisor() {
    let inactive = WorkerdTransport::new(Arc::new(Mutex::new(None)));
    let candidate = ValidationCandidate {
        instance_id: InstanceId::generate(),
        worker_id: WorkerId::generate(),
        version_id: VersionId::generate(),
        worker_code_sha256: [0x11; 32],
    };
    let namespace = open_compute_core::ResourceId::generate();
    let mut object_bytes = [3_u8; 32];
    object_bytes[..8].copy_from_slice(&open_compute_core::durable_object_namespace_prefix(
        namespace,
    ));
    let delete_auth = AuthorizedDurableObjectDelete {
        object_id: open_compute_core::DurableObjectId::for_namespace(object_bytes, namespace)
            .unwrap(),
        object_generation: 1,
        host_key: "host-key".to_owned(),
    };

    assert_eq!(
        inactive
            .rotate_generation(Duration::from_millis(50))
            .await
            .unwrap_err()
            .code(),
        ErrorCode::RuntimeUnavailable
    );
    assert_eq!(
        inactive
            .validate_deployment(candidate.clone())
            .await
            .unwrap_err()
            .code(),
        ErrorCode::RuntimeUnavailable
    );
    assert_eq!(
        inactive
            .delete_durable_object(&delete_auth)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::RuntimeUnavailable
    );
    assert_eq!(
        inactive
            .validate_candidate(candidate, None, false)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::RuntimeUnavailable
    );
    // Non-matching generation recovery is a no-op.
    inactive
        .recover_worker_loader_revocation(open_compute_core::StartupId::generate())
        .await
        .unwrap();

    // Matching generation without a supervisor triggers rotate_generation and fails closed.
    let listener_dir = tempfile::tempdir_in("/tmp").unwrap();
    let mut with_gen = WorkerdTransport::for_test_endpoint(&listener_dir.path().join("none.sock"));
    let generation = open_compute_core::StartupId::generate();
    with_gen.test_generation = Some(generation);
    assert_eq!(
        with_gen
            .recover_worker_loader_revocation(generation)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::RuntimeUnavailable
    );
}

#[test]
fn validate_alarm_dispatch_result_checks_not_due_and_exhausted_shapes() {
    let not_due_ok = AlarmDispatchResult {
        outcome: AlarmDispatchOutcome::NotDue,
        scheduled_time_ms: Some(1_000),
        retry_count: Some(0),
        error_code: None,
    };
    assert!(validate_alarm_dispatch_result(not_due_ok).is_ok());

    let not_due_bad = AlarmDispatchResult {
        outcome: AlarmDispatchOutcome::NotDue,
        scheduled_time_ms: Some(1_000),
        retry_count: Some(0),
        error_code: Some("DO_RUNTIME_EXCEPTION".to_owned()),
    };
    assert!(validate_alarm_dispatch_result(not_due_bad).is_err());

    let exhausted_ok = AlarmDispatchResult {
        outcome: AlarmDispatchOutcome::Exhausted,
        scheduled_time_ms: None,
        retry_count: None,
        error_code: Some("DO_RUNTIME_EXCEPTION".to_owned()),
    };
    assert!(validate_alarm_dispatch_result(exhausted_ok).is_ok());

    let exhausted_bad_code = AlarmDispatchResult {
        outcome: AlarmDispatchOutcome::Exhausted,
        scheduled_time_ms: None,
        retry_count: None,
        error_code: Some("OTHER".to_owned()),
    };
    assert!(validate_alarm_dispatch_result(exhausted_bad_code).is_err());

    let exhausted_with_schedule = AlarmDispatchResult {
        outcome: AlarmDispatchOutcome::Exhausted,
        scheduled_time_ms: Some(10),
        retry_count: None,
        error_code: Some("DO_RUNTIME_EXCEPTION".to_owned()),
    };
    assert!(validate_alarm_dispatch_result(exhausted_with_schedule).is_err());
}

#[test]
fn validate_queue_dispatch_request_rejects_oversized_body_and_bad_json() {
    use base64::Engine as _;
    let make_req = |body: &[u8], content_type: QueueContentType| QueueDispatchRequest {
        queue_name: "jobs".to_owned(),
        metadata: QueueDispatchMetadata::default(),
        messages: vec![QueueDispatchMessage {
            id: QueueMessageId::generate().to_string(),
            timestamp_ms: 1,
            attempts: 1,
            content_type,
            body_base64: base64::engine::general_purpose::STANDARD.encode(body),
        }],
    };

    assert!(validate_queue_dispatch_request(&make_req(b"hello", QueueContentType::Text)).is_ok());
    assert!(
        validate_queue_dispatch_request(&make_req(&[0xff, 0xfe], QueueContentType::Text)).is_err()
    );
    assert!(validate_queue_dispatch_request(&make_req(b"{bad", QueueContentType::Json)).is_err());
    assert!(
        validate_queue_dispatch_request(&make_req(
            &vec![b'a'; (QUEUE_MAX_MESSAGE_BYTES as usize) + 1],
            QueueContentType::Bytes,
        ))
        .is_err()
    );
}

#[tokio::test]
async fn stub_endpoint_covers_delete_validation_alarm_timeout_and_revoke_recovery() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let delete_calls = Arc::new(AtomicUsize::new(0));
    let validate_calls = Arc::new(AtomicUsize::new(0));
    let do_class_calls = Arc::new(AtomicUsize::new(0));
    let alarm_calls = Arc::new(AtomicUsize::new(0));

    let listener_dir = tempfile::tempdir_in("/tmp").unwrap();
    let listener_path = listener_dir.path().join("runtime.sock");
    let listener = tokio::net::UnixListener::bind(&listener_path).unwrap();

    let app = Router::new()
        .route(
            "/internal/do-delete",
            post({
                let delete_calls = delete_calls.clone();
                move || {
                    let n = delete_calls.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if n == 0 {
                            StatusCode::NO_CONTENT
                        } else {
                            StatusCode::INTERNAL_SERVER_ERROR
                        }
                    }
                }
            }),
        )
        .route(
            "/internal/do-alarm",
            post({
                let alarm_calls = alarm_calls.clone();
                move || {
                    let n = alarm_calls.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if n == 0 {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            "{}".into_response()
                        } else {
                            "{}".into_response()
                        }
                    }
                }
            }),
        )
        .route(
            "/internal/worker-loaders/revoke",
            post(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
        )
        .fallback({
            let validate_calls = validate_calls.clone();
            let do_class_calls = do_class_calls.clone();
            move |request: Request| {
                let is_do = request.uri().path() == "/internal/validate-do";
                let validate_calls = validate_calls.clone();
                let do_class_calls = do_class_calls.clone();
                async move {
                    if is_do {
                        match do_class_calls.fetch_add(1, Ordering::SeqCst) {
                            0 => StatusCode::NO_CONTENT,
                            1 => StatusCode::NOT_FOUND,
                            _ => StatusCode::INTERNAL_SERVER_ERROR,
                        }
                    } else {
                        match validate_calls.fetch_add(1, Ordering::SeqCst) {
                            0 => StatusCode::NO_CONTENT,
                            1 => StatusCode::NOT_FOUND,
                            2 => StatusCode::UNPROCESSABLE_ENTITY,
                            3 => StatusCode::CONFLICT,
                            4 => StatusCode::INTERNAL_SERVER_ERROR,
                            5 => StatusCode::IM_A_TEAPOT,
                            _ => StatusCode::NO_CONTENT,
                        }
                    }
                }
            }
        });

    let (shutdown, receiver) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = receiver.await;
            })
            .await
            .unwrap();
    });

    let transport = WorkerdTransport::for_test_endpoint(&listener_path);
    let namespace = open_compute_core::ResourceId::generate();
    let mut object_bytes = [9_u8; 32];
    object_bytes[..8].copy_from_slice(&open_compute_core::durable_object_namespace_prefix(
        namespace,
    ));
    let object_id =
        open_compute_core::DurableObjectId::for_namespace(object_bytes, namespace).unwrap();
    let delete_auth = AuthorizedDurableObjectDelete {
        object_id,
        object_generation: 2,
        host_key: "host-key".to_owned(),
    };
    transport.delete_durable_object(&delete_auth).await.unwrap();
    assert_eq!(
        transport
            .delete_durable_object(&delete_auth)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::DoStorageUnavailable
    );

    let candidate = ValidationCandidate {
        instance_id: InstanceId::generate(),
        worker_id: WorkerId::generate(),
        version_id: VersionId::generate(),
        worker_code_sha256: [0x22; 32],
    };
    transport
        .probe_entrypoint(candidate.clone(), "Admin".to_owned())
        .await
        .unwrap();
    for expected_code in [
        ErrorCode::EntrypointNotFound,
        ErrorCode::BundleRuntimeInvalid,
        ErrorCode::RuntimeUnavailable,
        ErrorCode::RuntimeUnavailable,
        ErrorCode::RuntimeUnavailable,
    ] {
        assert_eq!(
            transport
                .probe_entrypoint(candidate.clone(), "Admin".to_owned())
                .await
                .unwrap_err()
                .code(),
            expected_code
        );
    }
    let expected_gen = transport.current_generation().unwrap();
    assert_eq!(
        transport
            .validate_deployment(candidate.clone())
            .await
            .unwrap(),
        expected_gen
    );

    transport
        .validate_durable_object_class(candidate.clone(), "MyDo".to_owned())
        .await
        .unwrap();
    assert_eq!(
        transport
            .validate_durable_object_class(candidate.clone(), "Missing".to_owned())
            .await
            .unwrap_err()
            .code(),
        ErrorCode::DoClassNotFound
    );
    assert_eq!(
        transport
            .validate_durable_object_class(candidate, "Broken".to_owned())
            .await
            .unwrap_err()
            .code(),
        ErrorCode::RuntimeUnavailable
    );

    let job = ClaimedJob {
        id: "job-1".to_owned(),
        namespace_resource_id: namespace,
        object_id,
        object_generation: 2,
        row_token: uuid::Uuid::new_v4().to_string(),
        due_at_ms: 1_000,
        target_version_id: VersionId::generate(),
        execution_generation: 1,
        retry_count: 0,
    };
    assert_eq!(
        transport
            .dispatch_alarm(&job, Duration::from_millis(20))
            .await
            .unwrap_err()
            .code(),
        ErrorCode::DoDispatchTimeout
    );
    assert_eq!(
        transport
            .dispatch_alarm(&job, Duration::from_secs(2))
            .await
            .unwrap_err()
            .code(),
        ErrorCode::SchedulerInternalProtocolError
    );

    // Revoke failure invokes recover_worker_loader_revocation (which fails closed without a supervisor).
    assert_eq!(
        transport
            .revoke_worker_loader_prefix(format!("{}/", "a".repeat(64)), expected_gen)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::RuntimeUnavailable
    );

    drop(transport);
    shutdown.send(()).unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn request_endpoint_loopback_https_reports_connect_error_for_closed_port() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let mtls = open_compute_runtime::mtls::GenerationMtls::generate().unwrap();
    let endpoint = open_compute_runtime::IngressEndpoint::LoopbackHttps {
        addr,
        tls_client_config: mtls.ingress_client_config(),
        server_name: open_compute_runtime::mtls::GenerationMtls::ingress_server_name().unwrap(),
    };
    let transport = WorkerdTransport::new(Arc::new(Mutex::new(None)));
    let request = Request::builder()
        .method(Method::GET)
        .uri("https://runtime/health")
        .body(Body::empty())
        .unwrap();
    assert!(
        transport
            .request_endpoint(&endpoint, request)
            .await
            .is_err()
    );
}
