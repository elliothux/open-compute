use super::kv::MAX_FRAME_BODY_BYTES;
use super::*;
use crate::metrics::MetricsRegistry;
use open_compute_core::clock::SystemClock;
use open_compute_core::config::{DataConfig, DurableObjectsConfig, MetricsConfig, QueuesConfig};
use open_compute_core::{
    CanonicalBindingConfig, CanonicalPermissions, InstanceId, RequestId, ResourceAvailability,
    ResourceId, ResourceState,
};
use open_compute_storage::bindings::VersionBindingRecord;
use open_compute_storage::resources::ResourceRecord;

#[test]
fn unavailable_executor_fails_closed() {
    assert_eq!(unavailable().code(), ErrorCode::ResourceUnavailable);
    let binding = authorized_binding();
    let executor = UnavailableKvBindingExecutor;
    assert_eq!(
        executor
            .execute(
                &binding,
                KvCommand::Delete {
                    key: "key".to_owned()
                }
            )
            .unwrap_err()
            .code(),
        ErrorCode::ResourceUnavailable
    );
    assert_eq!(
        executor
            .stream_get(&binding, "key", None, &mut |_| Ok(()))
            .unwrap_err()
            .code(),
        ErrorCode::ResourceUnavailable
    );
}

#[test]
fn protocol_parsers_and_error_mapping_cover_every_stable_class() {
    let version = VersionId::generate();
    let request = RequestId::generate();
    let mut headers = HeaderMap::new();
    headers.insert(VERSION_HEADER, version.to_string().parse().unwrap());
    headers.insert(REQUEST_HEADER, request.to_string().parse().unwrap());
    headers.insert(DESCRIPTOR_HEADER, "ab".repeat(32).parse().unwrap());
    headers.insert(header::CONTENT_TYPE, FRAME_CONTENT_TYPE.parse().unwrap());
    assert_eq!(
        parse_header::<VersionId>(&headers, VERSION_HEADER).unwrap(),
        version
    );
    assert_eq!(parse_digest(&headers).unwrap(), [0xab; 32]);
    assert!(valid_request_id(&headers));
    assert!(content_type_is(&headers, FRAME_CONTENT_TYPE));
    for rejected in [
        "application/vnd.open-compute.kv.v1+json",
        "application/vnd.open-compute.kv.v1+octet-stream",
    ] {
        headers.insert(header::CONTENT_TYPE, rejected.parse().unwrap());
        assert!(!content_type_is(&headers, FRAME_CONTENT_TYPE));
    }
    headers.insert(REQUEST_HEADER, "not-a-uuid".parse().unwrap());
    assert!(!valid_request_id(&headers));
    headers.remove(REQUEST_HEADER);
    assert!(!valid_request_id(&headers));
    headers.insert(DESCRIPTOR_HEADER, "bad".parse().unwrap());
    assert_eq!(
        parse_digest(&headers).unwrap_err().code(),
        ErrorCode::BindingProtocolError
    );
    assert_eq!(
        parse_json::<DoResolveRequest>(br#"{"key":"x","extra":true}"#)
            .err()
            .unwrap()
            .code(),
        ErrorCode::BindingProtocolError
    );

    for (code, status) in [
        (ErrorCode::BindingNotFound, StatusCode::NOT_FOUND),
        (ErrorCode::ResourceNotFound, StatusCode::NOT_FOUND),
        (ErrorCode::ServiceEntrypointNotFound, StatusCode::NOT_FOUND),
        (ErrorCode::DoNamespaceNotFound, StatusCode::NOT_FOUND),
        (ErrorCode::BindingPermissionDenied, StatusCode::FORBIDDEN),
        (ErrorCode::ServiceBindingDenied, StatusCode::FORBIDDEN),
        (
            ErrorCode::BindingLimitExceeded,
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (ErrorCode::ResourceNotReady, StatusCode::CONFLICT),
        (ErrorCode::ResourceReferenced, StatusCode::CONFLICT),
        (ErrorCode::ServiceTargetNotReady, StatusCode::CONFLICT),
        (
            ErrorCode::ResourceUnavailable,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (ErrorCode::KvResultUnknown, StatusCode::SERVICE_UNAVAILABLE),
        (
            ErrorCode::ServiceUnavailable,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (ErrorCode::ServiceTimeout, StatusCode::SERVICE_UNAVAILABLE),
        (
            ErrorCode::ServiceLimitExceeded,
            StatusCode::TOO_MANY_REQUESTS,
        ),
        (
            ErrorCode::SchedulerInternalProtocolError,
            StatusCode::BAD_REQUEST,
        ),
        (ErrorCode::DoClassNotFound, StatusCode::UNPROCESSABLE_ENTITY),
        (
            ErrorCode::DoRuntimeException,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            ErrorCode::BindingTypeMismatch,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            ErrorCode::BindingCapabilityUnsupported,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            ErrorCode::ResourceInvariantViolation,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (ErrorCode::KvCorrupt, StatusCode::UNPROCESSABLE_ENTITY),
        (ErrorCode::BindingProtocolError, StatusCode::BAD_REQUEST),
        (ErrorCode::Internal, StatusCode::INTERNAL_SERVER_ERROR),
    ] {
        let response = platform_error(&PlatformError::new(code, "test"));
        assert_eq!(response.status(), status);
        assert_eq!(response.headers().get(ERROR_HEADER).unwrap(), code.as_str());
    }
    assert_eq!(
        alarm_protocol_error().code(),
        ErrorCode::SchedulerInternalProtocolError
    );
}

#[tokio::test]
async fn error_envelope_exposes_only_stable_retry_semantics() {
    for (code, retryable, result_unknown) in [
        (ErrorCode::BindingNotFound, false, false),
        (ErrorCode::ResourceNotReady, true, false),
        (ErrorCode::ResourceUnavailable, true, false),
        (ErrorCode::BindingProtocolError, true, false),
        (ErrorCode::KvResultUnknown, false, true),
    ] {
        let response = platform_error(&PlatformError::new(code, "must not escape"));
        let body = to_bytes(response.into_body(), MAX_FRAME_BODY_BYTES)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], code.as_str());
        assert_eq!(value["error"]["retryable"], retryable);
        assert_eq!(value["error"]["resultUnknown"], result_unknown);
        assert!(
            !String::from_utf8(body.to_vec())
                .unwrap()
                .contains("must not escape")
        );
    }
}

#[tokio::test]
async fn private_boundary_rejects_before_lookup_and_observes_metrics() {
    let (_temp, storage) = storage();

    let state = BackendState {
        storage,

        pins: ResourcePins::new(),
        executor: Arc::new(UnavailableKvBindingExecutor),
        metrics: Some(Arc::new(
            MetricsRegistry::new(&MetricsConfig::default(), "test", "workerd").unwrap(),
        )),
        stream_budget: StreamBudget::new(2, 1),
        r2: None,
        d1: None,
        do_config: DurableObjectsConfig::default(),
        scheduler: None,
        queue: None,
        workflow: None,
        assets: None,
        services: None,
        cache: None,
        artifacts: None,
        browser: None,
        images: None,
        document_parser: None,
        ai_search: None,
    };
    let binding_id = BindingId::generate();
    let path = format!("/internal/bindings/v1/kv/{binding_id}/get");

    let wrong_method = handle(
        State(state.clone()),
        base_request(Method::GET, &path)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(wrong_method.status(), StatusCode::METHOD_NOT_ALLOWED);

    let too_large = handle(
        State(state.clone()),
        base_request(Method::POST, &path)
            .header(header::CONTENT_LENGTH, MAX_FRAME_BODY_BYTES + 1)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let invalid_path = handle(
        State(state.clone()),
        base_request(Method::POST, "/invalid")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(invalid_path.status(), StatusCode::NOT_FOUND);

    let missing_version = handle(
        State(state.clone()),
        base_request(Method::POST, &path)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(missing_version.status(), StatusCode::BAD_REQUEST);

    let version = VersionId::generate();
    let invalid_request_id = handle(
        State(state.clone()),
        base_request(Method::POST, &path)
            .header(VERSION_HEADER, version.to_string())
            .header(REQUEST_HEADER, "bad")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(invalid_request_id.status(), StatusCode::BAD_REQUEST);

    let invalid_digest = handle(
        State(state.clone()),
        authorized_request(&path, version)
            .header(DESCRIPTOR_HEADER, "bad")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(invalid_digest.status(), StatusCode::BAD_REQUEST);

    let wrong_content_type = handle(
        State(state.clone()),
        authorized_request(&path, version)
            .header(DESCRIPTOR_HEADER, "ab".repeat(32))
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        wrong_content_type.status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );

    for unavailable_product in [
        "/internal/ai/to-markdown/v1/parse",
        "/internal/ai-search/v1/call",
        "/internal/services/v1/call",
        "/internal/assets/v1/fetch",
        "/internal/cache/v1/match",
        "/internal/images/v1/info",
        "/internal/workflows/runs/missing",
        "/internal/bindings/v1/queue/missing/send",
        "/internal/bindings/v1/r2/missing/get",
        "/internal/bindings/v1/d1/missing/query",
    ] {
        let response = handle(
            State(state.clone()),
            base_request(Method::POST, unavailable_product)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "{unavailable_product}"
        );
    }

    let missing_binding = handle(
        State(state),
        authorized_request(&path, version)
            .header(DESCRIPTOR_HEADER, "ab".repeat(32))
            .header(header::CONTENT_TYPE, FRAME_CONTENT_TYPE)
            .body(Body::from(r#"{"key":"x"}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(missing_binding.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn alarm_and_durable_object_protocols_reject_malformed_frames() {
    let (_temp, storage) = storage();

    let state = BackendState {
        storage,

        pins: ResourcePins::new(),
        executor: Arc::new(UnavailableKvBindingExecutor),
        metrics: None,
        stream_budget: StreamBudget::new(2, 1),
        r2: None,
        d1: None,
        do_config: DurableObjectsConfig::default(),
        scheduler: None,
        queue: None,
        workflow: None,
        assets: None,
        services: None,
        cache: None,
        images: None,
        document_parser: None,
        ai_search: None,
        artifacts: None,
        browser: None,
    };
    let binding_id = BindingId::generate();
    let version = VersionId::generate();

    let valid_request_id = "550e8400-e29b-41d4-a716-446655440000";
    let alarm_request = |path: &str, body: Body| {
        base_request(Method::POST, path)
            .header(header::CONTENT_TYPE, "application/json")
            .header(REQUEST_HEADER, valid_request_id)
            .body(body)
            .unwrap()
    };
    for (request, status) in [
        (
            base_request(Method::POST, "/internal/alarms/v1/resolve")
                .body(Body::empty())
                .unwrap(),
            StatusCode::BAD_REQUEST,
        ),
        (
            alarm_request("/internal/alarms/v1/unknown", Body::empty()),
            StatusCode::NOT_FOUND,
        ),
        (
            alarm_request("/internal/alarms/v1/resolve", Body::from("{}")),
            StatusCode::BAD_REQUEST,
        ),
        (
            alarm_request("/internal/alarms/v1/resolve", Body::from(vec![b'x'; 4097])),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ] {
        assert_eq!(handle(State(state.clone()), request).await.status(), status);
    }

    let ready_path = format!("/internal/bindings/v1/do/{binding_id}/ready");
    let ready_request = |body: Body| {
        authorized_request(&ready_path, version)
            .header(header::CONTENT_TYPE, "application/json")
            .header(DESCRIPTOR_HEADER, "ab".repeat(32))
            .body(body)
            .unwrap()
    };
    for (request, status) in [
        (
            base_request(Method::POST, "/internal/bindings/v1/do/invalid/ready")
                .body(Body::empty())
                .unwrap(),
            StatusCode::NOT_FOUND,
        ),
        (
            base_request(Method::POST, &ready_path)
                .body(Body::empty())
                .unwrap(),
            StatusCode::BAD_REQUEST,
        ),
        (
            base_request(Method::POST, &ready_path)
                .header(header::CONTENT_TYPE, "application/json")
                .header(REQUEST_HEADER, valid_request_id)
                .body(Body::empty())
                .unwrap(),
            StatusCode::BAD_REQUEST,
        ),
        (
            authorized_request(&ready_path, version)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::empty())
                .unwrap(),
            StatusCode::BAD_REQUEST,
        ),
        (ready_request(Body::from("{}")), StatusCode::BAD_REQUEST),
        (
            ready_request(Body::from(vec![b'x'; 4097])),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ] {
        assert_eq!(handle(State(state.clone()), request).await.status(), status);
    }

    let resolve_path = format!("/internal/bindings/v1/do/{binding_id}/resolve");
    let resolve_request = |body: Body| {
        authorized_request(&resolve_path, version)
            .header("x-open-compute-do-operation", "fetch")
            .header(header::CONTENT_TYPE, "application/json")
            .header(DESCRIPTOR_HEADER, "ab".repeat(32))
            .body(body)
            .unwrap()
    };
    for (request, status) in [
        (
            base_request(Method::POST, &resolve_path)
                .body(Body::empty())
                .unwrap(),
            StatusCode::BAD_REQUEST,
        ),
        (
            base_request(Method::POST, "/internal/bindings/v1/do/invalid/resolve")
                .header("x-open-compute-do-operation", "fetch")
                .body(Body::empty())
                .unwrap(),
            StatusCode::NOT_FOUND,
        ),
        (
            base_request(Method::POST, &resolve_path)
                .header("x-open-compute-do-operation", "fetch")
                .body(Body::empty())
                .unwrap(),
            StatusCode::BAD_REQUEST,
        ),
        (
            authorized_request(&resolve_path, version)
                .header("x-open-compute-do-operation", "fetch")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::empty())
                .unwrap(),
            StatusCode::BAD_REQUEST,
        ),
        (
            base_request(Method::POST, &resolve_path)
                .header("x-open-compute-do-operation", "fetch")
                .header(header::CONTENT_TYPE, "application/json")
                .header(REQUEST_HEADER, valid_request_id)
                .body(Body::empty())
                .unwrap(),
            StatusCode::BAD_REQUEST,
        ),
        (resolve_request(Body::from("{}")), StatusCode::BAD_REQUEST),
        (
            resolve_request(Body::from(r#"{"objectId":"invalid"}"#)),
            StatusCode::BAD_REQUEST,
        ),
        (
            resolve_request(Body::from(vec![b'x'; 4097])),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ] {
        assert_eq!(handle(State(state.clone()), request).await.status(), status);
    }
}

#[tokio::test]
async fn listener_wrappers_bind_and_shutdown_cleanly() {
    let (_temp, storage) = storage();
    let listener_dir = tempfile::tempdir_in("/tmp").unwrap();

    let listener = bind_binding_backend(&listener_dir.path().join("backend.sock"))
        .await
        .unwrap();
    assert!(listener.path().is_absolute());
    serve_binding_backend(
        listener,
        storage,
        ResourcePins::new(),
        Arc::new(UnavailableKvBindingExecutor),
        None,
        None,
        None,
        open_compute_core::DurableObjectsConfig::default(),
        QueuesConfig::default(),
        open_compute_core::WorkflowsConfig::default(),
        None,
        async {},
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn document_parser_composition_wrapper_binds_every_owned_product_authority() {
    let fixture = crate::runtime_feature_fixture::RuntimeFeatureFixture::create(
        open_compute_workers::VersionRuntimeFeatures {
            compatibility_date: "2026-09-08".to_owned(),
            ..Default::default()
        },
    )
    .await;
    let pins = open_compute_workers::VersionPins::new();
    let assets = Arc::new(crate::asset_backend::AssetBindingService::new(
        fixture.storage.clone(),
        fixture.artifacts.clone(),
        fixture.artifact_cache.clone(),
        pins.clone(),
    ));
    let services = Arc::new(crate::service_invocations::ServiceInvocationRegistry::new(
        fixture.storage.clone(),
        pins,
    ));
    let parser = Arc::new(
        crate::document_parser_backend::DocumentParserBindingService::with_executable(
            fixture.storage.clone(),
            open_compute_core::DocumentParserConfig::default(),
            &open_compute_core::AiConfig::default(),
            std::env::current_exe().unwrap(),
        )
        .unwrap(),
    );
    let listener_dir = tempfile::tempdir_in("/tmp").unwrap();

    let listener = bind_binding_backend(&listener_dir.path().join("backend.sock"))
        .await
        .unwrap();
    serve_binding_backend_with_document_parser(
        listener,
        fixture.storage,
        ResourcePins::new(),
        Arc::new(UnavailableKvBindingExecutor),
        None,
        None,
        None,
        DurableObjectsConfig::default(),
        QueuesConfig::default(),
        open_compute_core::WorkflowsConfig::default(),
        None,
        assets,
        services,
        None,
        None,
        parser,
        async {},
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn service_invocation_boundary_rejects_unknown_and_malformed_requests() {
    let (_temp, storage) = storage();
    let registry = crate::service_invocations::ServiceInvocationRegistry::new(
        storage,
        open_compute_workers::VersionPins::new(),
    );

    let metrics = MetricsRegistry::new(&MetricsConfig::default(), "test", "workerd").unwrap();

    let unknown = handle_service_invocation(
        &registry,
        Some(&metrics),
        base_request(Method::POST, "/internal/services/v1/unknown")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

    let malformed = handle_service_invocation(
        &registry,
        Some(&metrics),
        Request::builder()
            .uri("/internal/services/v1/capabilities/begin")
            .body(Body::from("{}"))
            .unwrap(),
    )
    .await;
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);

    let oversized = handle_service_invocation(
        &registry,
        None,
        Request::builder()
            .uri("/internal/services/v1/resolve")
            .body(Body::from(vec![b'x'; 16 * 1024 + 1]))
            .unwrap(),
    )
    .await;
    assert_eq!(oversized.status(), StatusCode::BAD_REQUEST);

    for path in [
        "/internal/services/v1/resolve",
        "/internal/services/v1/retain",
        "/internal/services/v1/complete",
        "/internal/services/v1/release",
        "/internal/services/v1/root/complete",
        "/internal/services/v1/connect/finalize",
    ] {
        let response = handle_service_invocation(
            &registry,
            Some(&metrics),
            Request::builder().uri(path).body(Body::from("{}")).unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
    }
}

#[tokio::test]
async fn unavailable_optional_products_and_malformed_alarm_variants_fail_closed() {
    use open_compute_storage::bindings::NewVersionBinding;
    use open_compute_storage::durable_objects::DO_NAMESPACE_SCHEMA_VERSION;
    use open_compute_storage::resources::{
        ReserveResourceCreate, ResourceCreateReservation, ResourceRepository,
    };
    use open_compute_storage::worker_repository::{
        EffectiveResourceLimits, NewVersion, NewVersionProducts, VersionContentKind,
        WorkerRepository,
    };
    use std::collections::BTreeMap;

    let (temp, storage) = storage();
    let instance_id = storage.identity().instance_id;
    let workers = WorkerRepository::new(storage.db());
    let (worker, _) = workers
        .create_worker(instance_id, "alarm-worker", RequestId::generate(), 1, 100)
        .unwrap();
    let resources = ResourceRepository::new(storage.db());
    let ns = ResourceId::generate();
    let ResourceCreateReservation::Reserved(ns_resource) = resources
        .reserve_create(
            &ReserveResourceCreate {
                instance_id,
                kind: BindingKind::DoNamespace,
                name: "alarm-ns",
                idempotency_key: "alarm-ns-key",
                fingerprint_key_id: storage.crypto().fingerprint_key_id(),
                request_fingerprint: &[9; 32],
                resource_id: ns,
                driver_schema_version: DO_NAMESPACE_SCHEMA_VERSION,
                request_id: RequestId::generate(),
                now_ms: 1,
                expires_at_ms: i64::MAX,
            },
            100,
        )
        .unwrap()
    else {
        panic!("expected DO namespace reservation");
    };
    let do_repo = DurableObjectRepository::new(&storage);
    do_repo
        .ensure_namespace(&ns_resource, worker.id, "AlarmObject")
        .unwrap();
    resources.mark_ready(ns, 2).unwrap();

    let version_id = VersionId::generate();
    let do_binding_id = BindingId::generate();
    let do_desc = [0x44; 32];
    workers
        .insert_staging_version(
            &NewVersion {
                id: version_id,
                instance_id,
                worker_id: worker.id,
                content_kind: VersionContentKind::Worker,
                artifact_sha256: Some([1; 32]),
                artifact_size: Some(1),
                artifact_schema_version: Some(1),
                main_module: Some("index.js".to_owned()),
                worker_code_sha256: [2; 32],
                compatibility_date: "2026-09-08".to_owned(),
                compatibility_flags: Vec::new(),
                resource_limits: EffectiveResourceLimits::standard_defaults(),
                vars: BTreeMap::new(),
                secrets: BTreeMap::new(),
                request_id: RequestId::generate(),
                now_ms: 3,
            },
            &NewVersionProducts {
                bindings: &[NewVersionBinding {
                    id: do_binding_id,
                    name: "ALARM_DO".to_owned(),
                    kind: BindingKind::DoNamespace,
                    resource_id: ns,
                    resource_spec_generation: 1,
                    capability_version: 1,
                    permissions_json: serde_json::to_vec(&CanonicalPermissions::default()).unwrap(),
                    config_json: serde_json::to_vec(&CanonicalBindingConfig::default()).unwrap(),
                    descriptor_sha256: do_desc,
                }],
                ..Default::default()
            },
            100,
        )
        .unwrap();
    workers.begin_validation(version_id).unwrap();
    workers.mark_ready(version_id, 4).unwrap();
    workers
        .promote(
            instance_id,
            worker.id,
            version_id,
            None,
            RequestId::generate(),
            5,
        )
        .unwrap();

    let mut obj_bytes = [5_u8; 32];
    obj_bytes[..8].copy_from_slice(&open_compute_core::durable_object_namespace_prefix(ns));
    let obj = DurableObjectId::for_namespace(obj_bytes, ns).unwrap();
    let dispatch = do_repo
        .authorize_dispatch(do_binding_id, version_id, &do_desc, obj, 6, true)
        .unwrap();
    do_repo
        .finish_object_create(ns, obj, dispatch.object_generation, 7)
        .unwrap();
    let scheduler = SchedulerStore::open(
        &temp.path().join("scheduler.sqlite"),
        5_000,
        10,
        instance_id,
    )
    .unwrap();

    let state = BackendState {
        storage,
        pins: ResourcePins::new(),
        executor: Arc::new(UnavailableKvBindingExecutor),
        metrics: None,
        stream_budget: StreamBudget::new(2, 1),
        r2: None,
        d1: None,
        do_config: DurableObjectsConfig::default(),
        scheduler: Some(Arc::new(scheduler)),
        queue: None,
        workflow: None,
        assets: None,
        services: None,
        cache: None,
        images: None,
        document_parser: None,
        ai_search: None,
        artifacts: None,
        browser: None,
    };

    for path in [
        "/internal/services/v1/private-http",
        "/internal/browser-actions/v1/click",
        "/internal/browser/v1/session",
        "/internal/bindings/v1/artifacts/list",
    ] {
        let response = handle(
            State(state.clone()),
            base_request(Method::POST, path)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }

    let valid_request_id = "550e8400-e29b-41d4-a716-446655440000";
    let alarm_req = |op: &str, extra: serde_json::Value| {
        let mut payload = serde_json::json!({
            "namespaceResourceId": ns,
            "objectId": obj,
            "objectGeneration": dispatch.object_generation,
        });
        if let (Some(base), Some(add)) = (payload.as_object_mut(), extra.as_object()) {
            for (k, v) in add {
                base.insert(k.clone(), v.clone());
            }
        }
        base_request(Method::POST, &format!("/internal/alarms/v1/{op}"))
            .header(header::CONTENT_TYPE, "application/json")
            .header(REQUEST_HEADER, valid_request_id)
            .body(Body::from(payload.to_string()))
            .unwrap()
    };

    // Valid resolve returns 200 with authority JSON.
    let resolved = handle(
        State(state.clone()),
        alarm_req("resolve", serde_json::json!({})),
    )
    .await;
    assert_eq!(resolved.status(), StatusCode::OK);

    // Malformed payloads reach every alarm operation validation branch (handlers.rs:505-569).
    for (op, extra) in [
        ("resolve", serde_json::json!({"scheduledTimeMs": 100})),
        ("begin", serde_json::json!({})),
        (
            "begin",
            serde_json::json!({"rowToken": "r1", "retryCount": 1}),
        ),
        ("upsert", serde_json::json!({"rowToken": "r1"})),
        ("delete", serde_json::json!({"retryCount": 1})),
        ("delete", serde_json::json!({})),
        ("clear", serde_json::json!({"rowToken": "r1"})),
    ] {
        let response = handle(State(state.clone()), alarm_req(op, extra)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "alarm {op}");
    }
}

#[tokio::test]
async fn kv_handle_rejects_wrong_binding_kind_and_read_only_write() {
    use open_compute_storage::bindings::NewVersionBinding;
    use open_compute_storage::resources::{
        ReserveResourceCreate, ResourceCreateReservation, ResourceRepository,
    };
    use open_compute_storage::worker_repository::{
        EffectiveResourceLimits, NewVersion, NewVersionProducts, VersionContentKind,
        WorkerRepository,
    };
    use std::collections::BTreeMap;

    let (_temp, storage) = storage();
    let instance_id = storage.identity().instance_id;
    let workers = WorkerRepository::new(storage.db());
    let (worker, _) = workers
        .create_worker(instance_id, "api", RequestId::generate(), 1, 100)
        .unwrap();
    let resources = ResourceRepository::new(storage.db());
    let reserve = |id: ResourceId, kind: BindingKind, name: &str, key: &str| {
        let ResourceCreateReservation::Reserved(_) = resources
            .reserve_create(
                &ReserveResourceCreate {
                    instance_id,
                    kind,
                    name,
                    idempotency_key: key,
                    fingerprint_key_id: storage.crypto().fingerprint_key_id(),
                    request_fingerprint: &[1; 32],
                    resource_id: id,
                    driver_schema_version: 1,
                    request_id: RequestId::generate(),
                    now_ms: 1,
                    expires_at_ms: i64::MAX,
                },
                100,
            )
            .unwrap()
        else {
            panic!("expected resource reservation");
        };
        resources.mark_ready(id, 2).unwrap();
    };
    let r2_id = ResourceId::generate();
    let kv_id = ResourceId::generate();
    let do_id = ResourceId::generate();
    reserve(r2_id, BindingKind::R2Bucket, "bucket", "r2-key");
    reserve(kv_id, BindingKind::KvNamespace, "kv", "kv-key");
    reserve(do_id, BindingKind::DoNamespace, "do-ns", "do-key");

    let version_id = VersionId::generate();
    let r2_binding_id = BindingId::generate();
    let kv_binding_id = BindingId::generate();
    let do_binding_id = BindingId::generate();
    let r2_desc = [0x11; 32];
    let kv_desc = [0x22; 32];
    let do_desc = [0x33; 32];
    let rw_perms = serde_json::to_vec(&CanonicalPermissions::default()).unwrap();
    let ro_perms = serde_json::to_vec(&CanonicalPermissions {
        read: true,
        write: false,
    })
    .unwrap();
    let cfg_json = serde_json::to_vec(&CanonicalBindingConfig::default()).unwrap();
    workers
        .insert_staging_version(
            &NewVersion {
                id: version_id,
                instance_id,
                worker_id: worker.id,
                content_kind: VersionContentKind::Worker,
                artifact_sha256: Some([1; 32]),
                artifact_size: Some(1),
                artifact_schema_version: Some(1),
                main_module: Some("index.js".to_owned()),
                worker_code_sha256: [2; 32],
                compatibility_date: "2026-09-08".to_owned(),
                compatibility_flags: Vec::new(),
                resource_limits: EffectiveResourceLimits::standard_defaults(),
                vars: BTreeMap::new(),
                secrets: BTreeMap::new(),
                request_id: RequestId::generate(),
                now_ms: 3,
            },
            &NewVersionProducts {
                bindings: &[
                    NewVersionBinding {
                        id: r2_binding_id,
                        name: "BUCKET".to_owned(),
                        kind: BindingKind::R2Bucket,
                        resource_id: r2_id,
                        resource_spec_generation: 1,
                        capability_version: 1,
                        permissions_json: rw_perms.clone(),
                        config_json: cfg_json.clone(),
                        descriptor_sha256: r2_desc,
                    },
                    NewVersionBinding {
                        id: kv_binding_id,
                        name: "KV_RO".to_owned(),
                        kind: BindingKind::KvNamespace,
                        resource_id: kv_id,
                        resource_spec_generation: 1,
                        capability_version: 1,
                        permissions_json: ro_perms,
                        config_json: cfg_json.clone(),
                        descriptor_sha256: kv_desc,
                    },
                    NewVersionBinding {
                        id: do_binding_id,
                        name: "MY_DO".to_owned(),
                        kind: BindingKind::DoNamespace,
                        resource_id: do_id,
                        resource_spec_generation: 1,
                        capability_version: 1,
                        permissions_json: rw_perms,
                        config_json: cfg_json,
                        descriptor_sha256: do_desc,
                    },
                ],
                ..Default::default()
            },
            100,
        )
        .unwrap();
    workers.begin_validation(version_id).unwrap();
    workers.mark_ready(version_id, 4).unwrap();

    let metrics = MetricsRegistry::new(&MetricsConfig::default(), "test", "workerd").unwrap();
    let state = BackendState {
        storage,
        pins: ResourcePins::new(),
        executor: Arc::new(UnavailableKvBindingExecutor),
        metrics: Some(Arc::new(metrics)),
        stream_budget: StreamBudget::new(2, 1),
        r2: None,
        d1: None,
        do_config: DurableObjectsConfig::default(),
        scheduler: None,
        queue: None,
        workflow: None,
        assets: None,
        services: None,
        cache: None,
        images: None,
        document_parser: None,
        ai_search: None,
        artifacts: None,
        browser: None,
    };

    let send_kv = |id: BindingId, op: &str, desc: [u8; 32]| {
        authorized_request(&format!("/internal/bindings/v1/kv/{id}/{op}"), version_id)
            .header(DESCRIPTOR_HEADER, hex::encode(desc))
            .header(header::CONTENT_TYPE, FRAME_CONTENT_TYPE)
            .body(Body::empty())
            .unwrap()
    };

    // Wrong binding kind (R2 binding hit on KV route) -> 422 BindingCapabilityUnsupported.
    assert_eq!(
        handle(State(state.clone()), send_kv(r2_binding_id, "get", r2_desc))
            .await
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // Read-only KV binding hit with write op -> 403 BindingPermissionDenied.
    assert_eq!(
        handle(State(state.clone()), send_kv(kv_binding_id, "put", kv_desc))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );

    // DO ready acknowledgement with mismatched namespace_resource_id -> 400 DoInternalProtocolError.
    let other_ns = ResourceId::generate();
    let mut obj_bytes = [6_u8; 32];
    obj_bytes[..8].copy_from_slice(&open_compute_core::durable_object_namespace_prefix(
        other_ns,
    ));
    let obj = DurableObjectId::for_namespace(obj_bytes, other_ns).unwrap();
    let mismatch_ready = authorized_request(
        &format!("/internal/bindings/v1/do/{do_binding_id}/ready"),
        version_id,
    )
    .header(DESCRIPTOR_HEADER, hex::encode(do_desc))
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(
        serde_json::json!({
            "namespaceResourceId": other_ns,
            "objectId": obj,
            "objectGeneration": 1,
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(
        handle(State(state), mismatch_ready).await.status(),
        StatusCode::BAD_REQUEST
    );
}

fn base_request(method: Method, path: &str) -> axum::http::request::Builder {
    Request::builder().method(method).uri(path)
}

fn authorized_request(path: &str, version: VersionId) -> axum::http::request::Builder {
    base_request(Method::POST, path)
        .header(VERSION_HEADER, version.to_string())
        .header(REQUEST_HEADER, "550e8400-e29b-41d4-a716-446655440000")
}

pub(super) fn storage() -> (tempfile::TempDir, Arc<PlatformStorage>) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let storage = PlatformStorage::bootstrap(
        &DataConfig {
            path: root.clone(),
            master_key_file: root.join("keys/master.key"),
            master_key_env: None,
            sqlite_busy_timeout_ms: 5_000,
            free_space_soft_bytes: 1_073_741_824,
            free_space_hard_bytes: 268_435_456,
        },
        &SystemClock,
    )
    .unwrap();
    (temp, Arc::new(storage))
}

pub(super) fn authorized_binding() -> AuthorizedBinding {
    let account_id = InstanceId::generate();
    let resource_id = ResourceId::generate();
    AuthorizedBinding {
        binding: VersionBindingRecord {
            id: BindingId::generate(),
            version_id: VersionId::generate(),
            name: "KV".to_owned(),
            kind: BindingKind::KvNamespace,
            resource_id,
            resource_spec_generation: 1,
            capability_version: 1,
            permissions: CanonicalPermissions::default(),
            config: CanonicalBindingConfig::default(),
            descriptor_sha256: [0; 32],
            created_at_ms: 1,
        },
        resource: ResourceRecord {
            id: resource_id,
            instance_id: account_id,
            kind: BindingKind::KvNamespace,
            name: "cache".to_owned(),
            state: ResourceState::Ready,
            availability: ResourceAvailability::Healthy,
            availability_code: None,
            spec_generation: 1,
            driver_schema_version: 1,
            created_at_ms: 1,
            updated_at_ms: 1,
            deleted_at_ms: None,
        },
        instance_id: account_id,
    }
}
