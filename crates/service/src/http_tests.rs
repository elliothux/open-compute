use super::*;

use axum::body::to_bytes;
use axum::middleware;
use axum::routing::post;
use open_compute_core::config::{MetricsConfig, SecretReference};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::AtomicI32;
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;

#[tokio::test]
async fn accepted_tcp_sockets_disable_nagle() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut wrapped = nodelay_listener(listener);
    let client =
        tokio::spawn(async move { tokio::net::TcpStream::connect(address).await.unwrap() });
    let (stream, _) = axum::serve::Listener::accept(&mut wrapped).await;
    assert!(stream.nodelay().unwrap());
    client.await.unwrap();
}

#[tokio::test]
async fn gateway_upstream_owns_only_its_private_socket() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let path = directory.path().join("gateway-upstream.sock");
    fs::write(&path, b"preserve").unwrap();
    assert!(PrivateUnixListener::bind(path.clone()).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"preserve");
    fs::remove_file(&path).unwrap();

    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755)).unwrap();
    let upstream = PrivateUnixListener::bind(path.clone()).unwrap();
    assert_eq!(
        fs::metadata(directory.path()).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    drop(upstream);
    assert!(!path.exists());
}

#[tokio::test]
async fn gateway_upstream_rejects_peers_until_current_caddy_pid_is_set() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let path = directory.path().join("gateway-upstream.sock");
    let mut socket = PrivateUnixListener::bind(path.clone()).unwrap();
    let pid = Arc::new(AtomicI32::new(0));
    let mut listener = TrustedCaddyListener {
        listener: socket.take_listener().unwrap(),
        caddy_pid: pid.clone(),
    };
    let accepted = tokio::spawn(async move {
        let (mut stream, _) = axum::serve::Listener::accept(&mut listener).await;
        stream.write_all(b"ok").await.unwrap();
    });
    let mut denied = tokio::net::UnixStream::connect(&path).await.unwrap();
    let mut bytes = [0u8; 2];
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(2), denied.read(&mut bytes))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    pid.store(i32::MAX, Ordering::Release);
    let mut wrong_pid = tokio::net::UnixStream::connect(&path).await.unwrap();
    assert_eq!(wrong_pid.read(&mut bytes).await.unwrap(), 0);
    pid.store(
        i32::try_from(std::process::id()).unwrap(),
        Ordering::Release,
    );
    let mut allowed = tokio::net::UnixStream::connect(&path).await.unwrap();
    allowed.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"ok");
    accepted.await.unwrap();
}

fn metrics() -> Arc<MetricsRegistry> {
    Arc::new(MetricsRegistry::new(&MetricsConfig::default(), "test", "workerd").unwrap())
}

#[tokio::test]
async fn private_gateway_router_has_no_platform_paths() {
    let state = HttpState::for_test(HealthCoordinator::new(), metrics(), true, None);
    let probe = gateway_router(state.clone())
        .oneshot(
            Request::builder()
                .uri("/__open_compute_gateway_probe__")
                .header(header::HOST, "probe.gateway-test.open-compute.dev")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(probe.status(), StatusCode::NO_CONTENT);
    assert_eq!(probe.headers()["x-open-compute-gateway-probe"], "1");
    for path in ["/health/live", "/client/v4/accounts/x", "/operator", "/"] {
        let response = gateway_router(state.clone())
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header(header::HOST, "app.gateway-test.open-compute.dev")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn control_body_bounds_do_not_cap_tenant_fallbacks() {
    let state = HttpState::for_test(HealthCoordinator::new(), metrics(), true, None);
    for router in [public_router(state.clone()), merged_router(state.clone())] {
        for path in ["/upload", "/custom-host/upload"] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(path)
                        .header(header::CONTENT_LENGTH, 16 * 1024)
                        .body(Body::from(vec![b'x'; 16 * 1024]))
                        .unwrap(),
                )
                .await
                .unwrap();
            // No Worker API is attached: reaching ingress returns 404, not 413.
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .header("x-large", "x".repeat(MAX_HEADER_BYTES + 1))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        }
    }
    for router in [admin_router(state.clone()), merged_router(state)] {
        for (path, limit) in [
            ("/operator", MAX_BODY),
            ("/client/v4/accounts/a/workers/scripts", MAX_V4_BODY),
        ] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(path)
                        .header(header::CONTENT_LENGTH, limit + 1)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        }
    }
}

#[tokio::test]
async fn localhost_worker_authority_precedes_platform_paths() {
    let state = HttpState::for_test(HealthCoordinator::new(), metrics(), false, None);
    for host in [
        "app.account.localhost",
        "APP.ACCOUNT.LOCALHOST",
        "app.account.localhost.",
        "app.account.localhost:not-a-port",
    ] {
        let response = merged_router(state.clone())
            .oneshot(
                Request::builder()
                    .uri("/health/live")
                    .header(header::HOST, host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{host}");
    }
}

#[tokio::test]
async fn metrics_auth_state_conversion_and_bounded_route_labels_are_covered() {
    for (path, expected) in [
        ("/health/live", "/health/live"),
        ("/health/ready", "/health/ready"),
        ("/metrics", "/metrics"),
        (
            "/client/v4/open-compute/system/status",
            "/client/v4/open-compute/*",
        ),
        (
            "/client/v4/accounts/a/workers/scripts",
            "/client/v4/accounts/:account/*",
        ),
        ("/tenant-controlled", "/other"),
    ] {
        assert_eq!(bound_route(path), expected);
    }
    assert_eq!(
        product_operation("/client/v4/accounts/a/storage/kv/namespaces"),
        Some(OperationClass::Kv)
    );
    assert_eq!(product_operation("/tenant/request"), None);

    let health = HealthCoordinator::new();
    let authenticated = HttpState::for_test(
        health.clone(),
        metrics(),
        true,
        Some(SecretString::new("admin-secret")),
    );
    let response = admin_router(authenticated)
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header(header::AUTHORIZATION, "Bearer admin-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        CONTENT_TYPE
    );
    assert!(
        !to_bytes(response.into_body(), 256 * 1024)
            .await
            .unwrap()
            .is_empty()
    );

    let protected = HttpState::for_test(
        health,
        metrics(),
        true,
        Some(SecretString::new("admin-secret")),
    );
    let response = admin_router(protected)
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn product_error_extension_updates_admission_metrics_without_tenant_labels() {
    let registry = metrics();
    let state = HttpState::for_test(HealthCoordinator::new(), registry.clone(), true, None);
    let middleware_state = state.clone();
    let router = Router::new()
        .route(
            "/client/v4/accounts/a/storage/kv/namespaces",
            post(|| async {
                let mut response = StatusCode::TOO_MANY_REQUESTS.into_response();
                response
                    .extensions_mut()
                    .insert(ProductErrorCode(ErrorCode::QuotaExceeded));
                response
            }),
        )
        .layer(middleware::from_fn_with_state(
            middleware_state,
            bounds_middleware,
        ))
        .with_state(state);
    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/client/v4/accounts/a/storage/kv/namespaces")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let rendered = registry.render(&HealthCoordinator::new().snapshot());
    assert!(rendered.contains("platform_admission_total{operation=\"kv\",outcome=\"quota\"} 1"));
    assert!(rendered.contains("platform_quota_reject_total{product=\"kv\"} 1"));
}

#[tokio::test]
async fn test_support_runtime_restart_requires_auth_ack_and_an_attached_hook() {
    let calls = Arc::new(AtomicUsize::new(0));
    let hook_calls = calls.clone();
    let state = HttpState::for_test(
        HealthCoordinator::new(),
        metrics(),
        false,
        Some(SecretString::new("admin-secret")),
    )
    .with_test_runtime_restart(Arc::new(move || {
        hook_calls.fetch_add(1, Ordering::Relaxed);
        true
    }));
    let router = admin_router(state);
    let request = |auth: bool, acknowledge: bool| {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri("/__test/runtime/restart");
        if auth {
            request = request.header(header::AUTHORIZATION, "Bearer admin-secret");
        }
        if acknowledge {
            request = request.header("x-open-compute-test-ack", "restart-generation");
        }
        request.body(Body::empty()).unwrap()
    };
    assert_eq!(
        router
            .clone()
            .oneshot(request(false, true))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        router
            .clone()
            .oneshot(request(true, false))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        router.oneshot(request(true, true)).await.unwrap().status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[test]
fn state_constructor_resolves_file_auth_and_debug_is_redacted() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("admin.secret");
    let deployer = dir.path().join("deployer.secret");
    let read_only = dir.path().join("read-only.secret");
    fs::write(&secret, b"admin-secret").unwrap();
    fs::write(&deployer, b"deployer-secret").unwrap();
    fs::write(&read_only, b"read-only-secret").unwrap();
    for path in [&secret, &deployer, &read_only] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let server = open_compute_core::DaemonServerConfig {
        admin_auth: SecretReference {
            env: None,
            file: Some(secret),
        },
        ..open_compute_core::DaemonServerConfig::default()
    };
    let auth = InstanceAuthConfig {
        deployer_auth: SecretReference {
            env: None,
            file: Some(deployer),
        },
        read_only_auth: SecretReference {
            env: None,
            file: Some(read_only),
        },
    };
    let state = HttpState::for_test_with_auth(
        HealthCoordinator::new(),
        metrics(),
        true,
        false,
        &server,
        &auth,
    )
    .unwrap();
    let debug = format!("{state:?}");
    assert!(debug.contains("admin_auth: true"));
    assert!(!debug.contains("admin-secret"));
}

#[tokio::test]
async fn dashboard_surface_is_disabled_by_default() {
    let state = HttpState::for_test(
        HealthCoordinator::new(),
        metrics(),
        true,
        Some(SecretString::new("admin-secret")),
    );
    let router = admin_router(state);
    for path in [
        "/operator",
        "/operator/",
        "/operator/login",
        "/operator/index.html",
        "/operator/assets/index.js",
    ] {
        let response = router
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn dashboard_surface_serves_embedded_files_without_runtime() {
    let state = HttpState::for_test(
        HealthCoordinator::new(),
        metrics(),
        true,
        Some(SecretString::new("admin-secret")),
    )
    .with_dashboard_enabled(true);
    let router = admin_router(state);
    let files = embedded_dashboard_files();
    let index = files
        .iter()
        .find(|(path, _)| *path == "index.html")
        .unwrap()
        .1;
    for path in [
        "/operator",
        "/operator/",
        "/operator/index.html",
        "/operator/login",
        "/operator/accounts/workers?tab=1",
        "/operator/a.b/workers",
    ] {
        let response = router
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-cache");
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );
        assert_eq!(response.headers()[header::X_FRAME_OPTIONS], "DENY");
        assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
        assert!(
            response
                .headers()
                .contains_key(header::CONTENT_SECURITY_POLICY)
        );
        assert_eq!(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .as_ref(),
            index
        );
    }
    for (path, bytes) in files {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/operator/{path}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(response.headers()[header::CONTENT_TYPE], content_type(path));
        assert_eq!(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .as_ref(),
            *bytes
        );
    }
    for path in [
        "/operator/missing.js",
        "/operator/assets/missing.css",
        "/operator/missing.html",
    ] {
        let response = router
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
    let response = router
        .oneshot(
            Request::builder()
                .method("HEAD")
                .uri("/operator/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn legacy_operator_paths_return_not_found() {
    let state = HttpState::for_test(
        HealthCoordinator::new(),
        metrics(),
        true,
        Some(SecretString::new("admin-secret")),
    );
    for path in [
        "/v1/account",
        "/v1/accounts/a/workers",
        "/health/status",
        "/operator/metrics",
    ] {
        let response = admin_router(state.clone())
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header(header::AUTHORIZATION, "Bearer admin-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "path={path}");
    }
}

#[tokio::test]
async fn metrics_requires_canonical_unauthorized_envelope() {
    let state = HttpState::for_test(
        HealthCoordinator::new(),
        metrics(),
        true,
        Some(SecretString::new("admin-secret")),
    );
    let response = admin_router(state)
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"]["code"], "ADMIN_AUTH_REQUIRED");
}

#[tokio::test]
async fn system_status_remains_available_while_starting() {
    let state = HttpState::for_test(
        HealthCoordinator::new(),
        metrics(),
        false,
        Some(SecretString::new("admin-secret")),
    )
    .with_v4_tokens(
        SecretString::new("deployer-secret"),
        SecretString::new("read-secret"),
    );
    let response = admin_router(state)
        .oneshot(
            Request::builder()
                .uri("/client/v4/open-compute/system/status")
                .header(header::AUTHORIZATION, "Bearer admin-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["success"], true);
    assert_eq!(json["result"]["state"], "STARTING");
}

#[tokio::test]
async fn runtime_operator_control_returns_unavailable_without_supervisor() {
    let state = HttpState::for_test(
        HealthCoordinator::new(),
        metrics(),
        false,
        Some(SecretString::new("admin-secret")),
    );
    let response = admin_router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/__test/runtime/restart")
                .header(header::AUTHORIZATION, "Bearer admin-secret")
                .header("x-open-compute-test-ack", "restart-generation")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn public_listener_does_not_expose_operator_api() {
    let state = HttpState::for_test(
        HealthCoordinator::new(),
        metrics(),
        false,
        Some(SecretString::new("admin-secret")),
    );
    for path in ["/operator/", "/operator/api/v1/meta", "/operator/metrics"] {
        let response = public_router(state.clone())
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header(header::AUTHORIZATION, "Bearer admin-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "public listener must not serve operator path {path}"
        );
    }
}

#[tokio::test]
async fn merged_listener_neutrally_rejects_removed_operator_api() {
    let state = HttpState::for_test(
        HealthCoordinator::new(),
        metrics(),
        false,
        Some(SecretString::new("admin-secret")),
    );
    let response = merged_router(state)
        .oneshot(
            Request::builder()
                .uri("/operator/api/v1/meta")
                .header(header::AUTHORIZATION, "Bearer admin-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn operator_session_exchange_requires_same_origin_and_accepts_login_code() {
    use crate::dashboard_auth::DashboardAuth;
    use open_compute_core::StartupId;

    let auth = Arc::new(DashboardAuth::new(StartupId::generate()));
    let issued = auth.issue_login_code(std::time::SystemTime::now()).unwrap();
    let state = HttpState::for_test(
        HealthCoordinator::new(),
        metrics(),
        false,
        Some(SecretString::new("admin-secret")),
    )
    .with_dashboard_auth(auth.clone());
    let router = admin_router(state);

    let rejected = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/operator/session/exchange")
                .header(header::HOST, "127.0.0.1:8787")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(r#"{{"code":"{}"}}"#, issued.code)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);

    let accepted = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/operator/session/exchange")
                .header(header::HOST, "127.0.0.1:8787")
                .header(header::ORIGIN, "http://127.0.0.1:8787")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(r#"{{"code":"{}"}}"#, issued.code)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
    let body = to_bytes(accepted.into_body(), 64 * 1024).await.unwrap();
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let token = payload["session_token"].as_str().unwrap();
    assert!(auth.session_valid(token, std::time::SystemTime::now()));

    let revoked = router
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/operator/session")
                .header(header::HOST, "127.0.0.1:8787")
                .header(header::ORIGIN, "http://127.0.0.1:8787")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(revoked.status(), StatusCode::NO_CONTENT);
    assert!(!auth.session_valid(token, std::time::SystemTime::now()));
}

#[tokio::test]
async fn private_unix_listener_rejects_long_paths_before_creating_directories() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let parent = directory.path().join("x".repeat(104));
    assert!(PrivateUnixListener::bind(parent.join("internal.sock")).is_err());
    assert!(!parent.exists());
    assert!(PrivateUnixListener::bind(PathBuf::from("relative.sock")).is_err());
}
