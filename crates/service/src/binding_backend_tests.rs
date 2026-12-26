use super::*;
use crate::metrics::MetricsRegistry;
use open_compute_core::RequestId;
use open_compute_core::clock::SystemClock;
use open_compute_core::config::{DataConfig, DurableObjectsConfig, MetricsConfig, QueuesConfig};

#[test]
fn protocol_parsers_and_error_mapping_cover_every_stable_class() {
    let version = VersionId::generate();
    let request = RequestId::generate();
    let mut headers = HeaderMap::new();
    headers.insert(VERSION_HEADER, version.to_string().parse().unwrap());
    headers.insert(REQUEST_HEADER, request.to_string().parse().unwrap());
    headers.insert(DESCRIPTOR_HEADER, "ab".repeat(32).parse().unwrap());
    headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    assert_eq!(
        parse_header::<VersionId>(&headers, VERSION_HEADER).unwrap(),
        version
    );
    assert_eq!(parse_digest(&headers).unwrap(), [0xab; 32]);
    assert!(valid_request_id(&headers));
    assert!(content_type_is(&headers, "application/json"));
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
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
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
async fn private_boundary_rejects_removed_and_unavailable_product_routes() {
    let (_temp, storage) = storage();
    let state = BackendState {
        storage,
        pins: ResourcePins::new(),
        metrics: Some(Arc::new(
            MetricsRegistry::new(&MetricsConfig::default(), "test", "workerd").unwrap(),
        )),
        r2: None,
        d1: None,
        do_config: DurableObjectsConfig::default(),
        scheduler: None,
        queue: None,
        workflow: None,
        services: None,
        artifacts: None,
        browser: None,
        images: None,
        document_parser: None,
        ai_search: None,
    };
    let binding_id = BindingId::generate();
    let kv_path = format!("/internal/bindings/v1/kv/{binding_id}/get");

    let wrong_method = handle(
        State(state.clone()),
        base_request(Method::GET, &kv_path)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(wrong_method.status(), StatusCode::METHOD_NOT_ALLOWED);

    for unavailable_product in [
        "/invalid",
        &kv_path,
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
}

#[tokio::test]
async fn alarm_and_durable_object_protocols_reject_malformed_frames() {
    let (_temp, storage) = storage();

    let state = BackendState {
        storage,
        pins: ResourcePins::new(),
        metrics: None,
        r2: None,
        d1: None,
        do_config: DurableObjectsConfig::default(),
        scheduler: None,
        queue: None,
        workflow: None,
        services: None,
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
        None,
        None,
        None,
        DurableObjectsConfig::default(),
        QueuesConfig::default(),
        open_compute_core::WorkflowsConfig::default(),
        None,
        services,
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
