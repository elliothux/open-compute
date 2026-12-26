use super::*;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use open_compute_core::{InstanceId, RequestId, SecretString, VersionId};
use open_compute_storage::worker_repository::{
    NewVersion, NewVersionProducts, VersionContentKind, WorkerRepository,
};
use std::net::{IpAddr, Ipv4Addr};
use tower::ServiceExt as _;

async fn json(response: Response) -> serde_json::Value {
    serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap()).unwrap()
}

fn post(uri: &str, token: &str, body: &serde_json::Value) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap()
}

#[test]
fn wire_filters_normalize_all_supported_script_tail_shapes() {
    let wrangler: CreateTailBody =
        serde_json::from_value(serde_json::json!({"filters":[]})).unwrap();
    assert!(wrangler.filters.is_empty());
    let version = VersionId::generate();
    let values: Vec<TailFilterWire> = serde_json::from_value(serde_json::json!([
        {"sampling_rate":0.5},
        {"outcome":["ok"]},
        {"method":["get"]},
        {"header":{"key":"X-Test","query":"value"}},
        {"client_ip":["self","192.0.2.1"]},
        {"query":"needle"},
        {"scriptVersion":version.to_string()}
    ]))
    .unwrap();
    let peer = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let filters = values
        .into_iter()
        .map(|value| tail_filter(value, Some(peer)).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(filters.len(), 7);
    assert!(matches!(&filters[2], TailFilter::Method(value) if value == &["GET"]));
    assert!(matches!(&filters[3], TailFilter::Header { key, .. } if key == "x-test"));
    assert!(matches!(&filters[4], TailFilter::ClientIp(value) if value[0] == peer));

    for value in [
        serde_json::json!({"client_ip":["self"]}),
        serde_json::json!({"client_ip":["invalid"]}),
        serde_json::json!({"scriptVersion":"invalid"}),
    ] {
        let filter: TailFilterWire = serde_json::from_value(value).unwrap();
        assert!(tail_filter(filter, None).is_err());
    }
}

#[tokio::test]
async fn script_and_live_tail_routes_create_list_heartbeat_and_revoke_sessions() {
    let (_temp, _mock, state, account, storage) =
        crate::tests::initialized_worker_http_fixture().await;
    let worker = WorkerRepository::new(storage.db())
        .create_worker(account, "tail-worker", RequestId::generate(), 1, 100)
        .unwrap()
        .0;
    let observability = state.worker_api().unwrap().observability().unwrap().clone();
    let authority = crate::cloudflare_v4::accounts::V4InstanceContext::new(account, 1);
    let public_account = authority.public_id().to_owned();
    let app = crate::http::admin_router(
        state
            .with_v4_tokens(
                SecretString::new("deployer-token"),
                SecretString::new("read-token"),
            )
            .with_v4_instance_context(authority),
    );
    let tails = format!("/client/v4/accounts/{public_account}/workers/scripts/tail-worker/tails");
    for request in [
        Request::builder().uri(&tails).body(Body::empty()).unwrap(),
        Request::builder()
            .method(Method::DELETE)
            .uri(format!("{tails}/missing"))
            .body(Body::empty())
            .unwrap(),
    ] {
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let invalid_tail = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(&tails)
                .header(header::AUTHORIZATION, "Bearer read-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(invalid_tail.status(), StatusCode::BAD_REQUEST);
    let created = app
        .clone()
        .oneshot(post(
            &tails,
            "read-token",
            &serde_json::json!({"filters":[
                {"sampling_rate":0.5},
                {"outcome":["ok"]},
                {"method":["get"]},
                {"header":{"key":"X-Test","query":"value"}},
                {"query":"needle"},
                {"scriptVersion":VersionId::generate().to_string()}
            ]}),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::OK);
    let created = json(created).await;
    let tail_id = created["result"]["id"].as_str().unwrap().to_owned();
    let tail_url = created["result"]["url"].as_str().unwrap();
    assert!(tail_url.contains(&tail_id));
    let tail_ticket = url::Url::parse(tail_url)
        .unwrap()
        .path_segments()
        .unwrap()
        .next_back()
        .unwrap()
        .to_owned();
    let first_connection = observability.connect_tail(&tail_id, &tail_ticket).unwrap();
    assert!(observability.connect_tail(&tail_id, &tail_ticket).is_err());
    assert!(!observability.tail_overloaded(&tail_id));
    observability.disconnect_tail(&tail_id);
    drop(first_connection);
    let second_connection = observability.connect_tail(&tail_id, &tail_ticket).unwrap();
    observability.disconnect_tail(&tail_id);
    drop(second_connection);

    let listed = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&tails)
                .header(header::AUTHORIZATION, "Bearer read-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(listed.status(), StatusCode::OK);
    assert_eq!(json(listed).await["result"].as_array().unwrap().len(), 1);

    let live =
        format!("/client/v4/accounts/{public_account}/workers/observability/telemetry/live-tail");
    for uri in [&live, &format!("{live}/heartbeat")] {
        let unauthorized = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        let invalid = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .header(header::AUTHORIZATION, "Bearer deployer-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    }
    let created_live = app
        .clone()
        .oneshot(post(
            &live,
            "deployer-token",
            &serde_json::json!({
                "scriptId":"tail-worker",
                "filterCombination":"AND",
                "filters":[{"key":"source.message","operation":"includes","type":"string","value":"needle"}]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(created_live.status(), StatusCode::OK);
    let created_live = json(created_live).await;
    let live_url = created_live["result"]["wsUrl"].as_str().unwrap();
    let live_segments = url::Url::parse(live_url)
        .unwrap()
        .path_segments()
        .unwrap()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let live_id = &live_segments[live_segments.len() - 2];
    let live_ticket = live_segments.last().unwrap();
    assert!(observability.connect_tail(live_id, live_ticket).is_err());
    let live_connection = observability
        .connect_live_tail(live_id, live_ticket)
        .unwrap();
    assert!(
        observability
            .connect_live_tail(live_id, live_ticket)
            .is_err()
    );

    let heartbeat = app
        .clone()
        .oneshot(post(
            &format!("{live}/heartbeat"),
            "deployer-token",
            &serde_json::json!({"scriptId":"tail-worker"}),
        ))
        .await
        .unwrap();
    assert_eq!(heartbeat.status(), StatusCode::OK);
    drop(live_connection);
    observability.close_live_tail(live_id);
    assert!(observability.tail_expired(live_id));
    observability.disconnect_tail("missing");

    for body in [
        serde_json::json!({}),
        serde_json::json!({"scriptId":"missing"}),
        serde_json::json!({"scriptId":"tail-worker","filters":[{"key":"","operation":"exists","type":"string"}]}),
    ] {
        let response = app
            .clone()
            .oneshot(post(&live, "deployer-token", &body))
            .await
            .unwrap();
        assert!(!response.status().is_success());
    }

    let deleted = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("{tails}/{tail_id}"))
                .header(header::AUTHORIZATION, "Bearer read-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    let missing = app
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("{tails}/{tail_id}"))
                .header(header::AUTHORIZATION, "Bearer read-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    let extra = observability
        .create_tail(account, &worker, Vec::new(), RequestId::generate())
        .unwrap();
    assert_eq!(
        observability.list_tails(account, worker.id).unwrap().len(),
        1
    );
    assert!(
        observability
            .delete_tail(
                InstanceId::generate(),
                worker.id,
                &extra.id,
                RequestId::generate(),
            )
            .is_err()
    );
    observability.revoke_worker_tails(account, worker.id);
    assert_eq!(observability.session_count(), 0);
}

#[tokio::test]
async fn cursor_and_ingest_envelopes_are_cryptographically_bound_and_bounded() {
    let (_temp, _mock, state, account, _storage) =
        crate::tests::initialized_worker_http_fixture().await;
    let observability = state.worker_api().unwrap().observability().unwrap();
    let cursor = open_compute_storage::observability::ObservabilityEventCursor {
        timestamp_ms: 123,
        event_id: "event".to_owned(),
    };
    let encoded = observability
        .encode_cursor(account, "query", 10, 20, &cursor)
        .unwrap();
    assert_eq!(
        observability
            .decode_cursor(&encoded, account, "query", 10, 20)
            .unwrap(),
        cursor
    );
    for candidate in [
        "missing-separator".to_owned(),
        format!("{encoded}x"),
        encoded.replacen('.', ".not-base64.", 1),
    ] {
        assert!(
            observability
                .decode_cursor(&candidate, account, "query", 10, 20)
                .is_err()
        );
    }
    for (candidate_account, query, from, to) in [
        (InstanceId::generate(), "query", 10, 20),
        (account, "other", 10, 20),
        (account, "query", 11, 20),
        (account, "query", 10, 21),
    ] {
        assert!(
            observability
                .decode_cursor(&encoded, candidate_account, query, from, to)
                .is_err()
        );
    }

    for bytes in [
        Vec::new(),
        vec![b'x'; 256 * 1024 + 1],
        b"not-json".to_vec(),
        serde_json::to_vec(&serde_json::json!({
            "schemaVersion":2,
            "collectorEventId":"event",
            "identity":{},
            "items":[{}]
        }))
        .unwrap(),
    ] {
        assert!(observability.ingest(&bytes).is_err());
    }
    observability.observe_ingest_result(true);
    observability.observe_ingest_result(false);
    observability.observe_query(true, true, Duration::from_millis(1));
    observability.observe_query(false, false, Duration::from_millis(1));
    assert_eq!(observability.tail_drop_counts(), [0, 0]);
    assert!(observability.store().is_some());
    assert!(format!("{observability:?}").contains("ObservabilityService"));
}

#[tokio::test]
async fn authorized_ingest_fans_out_persists_and_enforces_the_session_limit() {
    let (_temp, _mock, state, account, storage) =
        crate::tests::initialized_worker_http_fixture().await;
    let repository = WorkerRepository::new(storage.db());
    let (created, _) = repository
        .create_worker(account, "ingest-worker", RequestId::generate(), 1, 100)
        .unwrap();
    let version_id = VersionId::generate();
    repository
        .insert_staging_version(
            &NewVersion {
                id: version_id,
                instance_id: account,
                worker_id: created.id,
                content_kind: VersionContentKind::Worker,
                artifact_sha256: Some([1; 32]),
                artifact_size: Some(100),
                artifact_schema_version: Some(1),
                main_module: Some("index.js".to_owned()),
                worker_code_sha256: [2; 32],
                compatibility_date: "2026-09-08".to_owned(),
                compatibility_flags: Vec::new(),
                resource_limits: open_compute_storage::worker_repository::EffectiveResourceLimits::standard_defaults(),
                vars: Default::default(),
                secrets: Default::default(),
                request_id: RequestId::generate(),
                now_ms: 2,
            },
            &NewVersionProducts::default(),
            100,
        )
        .unwrap();
    repository.begin_validation(version_id).unwrap();
    repository.mark_ready(version_id, 3).unwrap();
    let worker = repository
        .promote(
            account,
            created.id,
            version_id,
            None,
            RequestId::generate(),
            4,
        )
        .unwrap();
    let settings = repository
        .get_observability_settings(account, worker.id)
        .unwrap();
    let observability = state.worker_api().unwrap().observability().unwrap().clone();

    let tail = observability
        .create_tail(account, &worker, Vec::new(), RequestId::generate())
        .unwrap();
    let tail_ticket = url::Url::parse(&tail.url)
        .unwrap()
        .path_segments()
        .unwrap()
        .next_back()
        .unwrap()
        .to_owned();
    let mut tail_connection = observability.connect_tail(&tail.id, &tail_ticket).unwrap();
    let live = observability
        .create_live_tail(
            account,
            &worker,
            Combination::And,
            Vec::new(),
            RequestId::generate(),
        )
        .unwrap();
    let live_segments = url::Url::parse(&live.ws_url)
        .unwrap()
        .path_segments()
        .unwrap()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let live_id = &live_segments[live_segments.len() - 2];
    let live_ticket = live_segments.last().unwrap();
    let mut live_connection = observability
        .connect_live_tail(live_id, live_ticket)
        .unwrap();

    let loader_name = format!("{}/{}/{}", account, worker.id, version_id);
    let foreign_loader_name = format!(
        "{}/{}/{}",
        account,
        open_compute_core::WorkerId::generate(),
        version_id
    );
    let item = serde_json::json!({
        "outcome":"ok",
        "cpuTime":1.5,
        "wallTime":2.5,
        "event":{"request":{"method":"GET","headers":{"x-test":"value"}}},
        "logs":[{"level":"log","message":["hello",7]}],
        "exceptions":[{"message":"failure"}]
    });
    let mut same_name = item.clone();
    same_name["scriptName"] = serde_json::json!("ingest-worker");
    let mut loader_item = item.clone();
    loader_item["scriptName"] = serde_json::json!(loader_name);
    let body = serde_json::to_vec(&serde_json::json!({
        "schemaVersion":1,
        "collectorEventId":"collector-event",
        "batchTruncated":true,
        "identity":{
            "schemaVersion":1,
            "instanceId":account.to_string(),
            "workerId":worker.id.to_string(),
            "scriptName":worker.name.clone(),
            "versionId":version_id.to_string(),
            "deploymentId":worker.active_deployment_id.unwrap().to_string(),
            "routeGeneration":worker.route_generation,
            "observabilityGeneration":settings.generation,
            "enabled":settings.enabled,
            "logsEnabled":settings.logs_enabled,
            "headSamplingRate":settings.effective_head_sampling_rate(),
            "invocationLogs":settings.invocation_logs,
            "persist":settings.persist
        },
        "items":[
            item,
            same_name,
            loader_item,
            {"scriptName":7},
            {"scriptName":"invalid"},
            {"scriptName":foreign_loader_name}
        ]
    }))
    .unwrap();
    observability.ingest(&body).unwrap();

    let tail_frame = tokio::time::timeout(Duration::from_secs(1), tail_connection.receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(tail_frame.text.contains("ingest-worker"));
    let live_frame = tokio::time::timeout(Duration::from_secs(1), live_connection.receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(live_frame.text.contains("ingest-worker"));

    let store = observability.store().unwrap().clone();
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if !store
                .query_events(account, 0, i64::MAX, Some("ingest-worker"), None, 100)
                .unwrap()
                .is_empty()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    observability.revoke_worker_tails(account, worker.id);
    let maximum = usize::from(observability.config().max_tail_sessions_per_script);
    for _ in 0..maximum {
        observability
            .create_tail(account, &worker, Vec::new(), RequestId::generate())
            .unwrap();
    }
    assert_eq!(observability.session_count(), maximum);
    assert_eq!(
        observability
            .create_tail(account, &worker, Vec::new(), RequestId::generate())
            .unwrap_err()
            .code(),
        open_compute_core::ErrorCode::AdmissionBusy
    );
    observability.revoke_worker_tails(account, worker.id);
    // Wait for the background writer's in-flight batch/metrics update to release
    // SQLite handles before the temporary directory drops on Windows.
    drop(state);
    drop(observability);
    drop(storage);
    tokio::time::timeout(Duration::from_secs(1), async {
        while Arc::strong_count(&store) > 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(store);
}

#[test]
fn usage_query_rejects_missing_duplicate_invalid_and_unknown_parameters() {
    assert!(UsageQuery::parse(None).is_err());
    assert!(UsageQuery::parse(Some("from=1")).is_err());
    assert!(UsageQuery::parse(Some("to=2")).is_err());
    assert!(UsageQuery::parse(Some("from=1&from=2&to=3")).is_err());
    assert!(UsageQuery::parse(Some("from=1&to=2&extra=3")).is_err());
    assert!(UsageQuery::parse(Some("from=bad&to=2")).is_err());
    let parsed = UsageQuery::parse(Some("from=10&to=20")).unwrap();
    assert_eq!(parsed.from, 10);
    assert_eq!(parsed.to, 20);
}

#[tokio::test]
async fn direct_router_rejects_missing_v4_auth_context_and_invalid_usage_or_tail_inputs() {
    let (_temp, _mock, state, account, storage) =
        crate::tests::initialized_worker_http_fixture().await;
    let worker = WorkerRepository::new(storage.db())
        .create_worker(account, "tail-worker", RequestId::generate(), 1, 100)
        .unwrap()
        .0;
    let raw_app = router().with_state(state.clone());
    for (method, uri) in [
        (
            Method::GET,
            format!("/accounts/{account}/workers/observability/usage?from=1&to=2"),
        ),
        (
            Method::GET,
            format!("/accounts/{account}/workers/scripts/tail-worker/tails"),
        ),
        (
            Method::POST,
            format!("/accounts/{account}/workers/scripts/tail-worker/tails"),
        ),
        (
            Method::DELETE,
            format!("/accounts/{account}/workers/scripts/tail-worker/tails/missing"),
        ),
        (
            Method::POST,
            format!("/accounts/{account}/workers/observability/telemetry/live-tail"),
        ),
        (
            Method::POST,
            format!("/accounts/{account}/workers/observability/telemetry/live-tail/heartbeat"),
        ),
    ] {
        let response = raw_app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(&uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
    }

    let authority = crate::cloudflare_v4::accounts::V4InstanceContext::new(account, 1);
    let public_account = authority.public_id().to_owned();
    let app = crate::http::admin_router(
        state
            .with_v4_tokens(
                SecretString::new("deployer-token"),
                SecretString::new("read-token"),
            )
            .with_v4_instance_context(authority),
    );
    let usage_base = format!("/client/v4/accounts/{public_account}/workers/observability/usage");
    for query in ["from=1&from=2&to=3", "from=1&to=2&extra=3", "from=20&to=10"] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("{usage_base}?{query}"))
                    .header(header::AUTHORIZATION, "Bearer read-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(!response.status().is_success(), "{query}");
    }
    let now = open_compute_core::wall_time_ms();
    let usage_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("{usage_base}?from={}&to={now}", now - 1_000))
                .header(header::AUTHORIZATION, "Bearer read-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(usage_ok.status(), StatusCode::OK);

    let missing_tails =
        format!("/client/v4/accounts/{public_account}/workers/scripts/missing-worker/tails");
    let tails = format!(
        "/client/v4/accounts/{public_account}/workers/scripts/{}/tails",
        worker.name
    );
    let list_missing = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&missing_tails)
                .header(header::AUTHORIZATION, "Bearer read-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_missing.status(), StatusCode::NOT_FOUND);

    let delete_missing_script = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("{missing_tails}/missing"))
                .header(header::AUTHORIZATION, "Bearer read-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(delete_missing_script.status(), StatusCode::NOT_FOUND);

    let oversized = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(&tails)
                .header(header::AUTHORIZATION, "Bearer read-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(vec![b' '; MAX_TAIL_BODY + 1]))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(oversized.status(), StatusCode::BAD_REQUEST);

    let create_missing_script = app
        .clone()
        .oneshot(post(
            &missing_tails,
            "read-token",
            &serde_json::json!({"filters":[]}),
        ))
        .await
        .unwrap();
    assert_eq!(create_missing_script.status(), StatusCode::NOT_FOUND);

    let self_without_peer = app
        .clone()
        .oneshot(post(
            &tails,
            "read-token",
            &serde_json::json!({"filters":[{"client_ip":["self"]}]}),
        ))
        .await
        .unwrap();
    assert_eq!(self_without_peer.status(), StatusCode::BAD_REQUEST);

    let heartbeat_missing = app
        .oneshot(post(
            &format!(
                "/client/v4/accounts/{public_account}/workers/observability/telemetry/live-tail/heartbeat"
            ),
            "deployer-token",
            &serde_json::json!({"scriptId":"missing-worker"}),
        ))
        .await
        .unwrap();
    assert_eq!(heartbeat_missing.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn signed_tail_and_live_tail_websockets_enforce_protocol_and_relay_frames() {
    use futures::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::{Message as WsMessage, client::IntoClientRequest as _};

    let bare_state = HttpState::for_test(
        crate::health::HealthCoordinator::new(),
        Arc::new(
            crate::metrics::MetricsRegistry::new(
                &open_compute_core::MetricsConfig::default(),
                "test",
                "workerd",
            )
            .unwrap(),
        ),
        false,
        Some(SecretString::new("admin")),
    );
    let bare_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bare_addr = bare_listener.local_addr().unwrap();
    let bare_server = tokio::spawn(async move {
        let _ = axum::serve(bare_listener, signed_router().with_state(bare_state)).await;
    });
    let mut bare_tail_req = format!(
        "ws://{bare_addr}/open-compute/tails/{}/t1/ticket",
        InstanceId::generate()
    )
    .into_client_request()
    .unwrap();
    bare_tail_req
        .headers_mut()
        .insert(header::SEC_WEBSOCKET_PROTOCOL, "trace-v1".parse().unwrap());
    let err = tokio_tungstenite::connect_async(bare_tail_req)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        tokio_tungstenite::tungstenite::Error::Http(ref resp) if resp.status() == StatusCode::NOT_FOUND
    ));
    let err = tokio_tungstenite::connect_async(format!(
        "ws://{bare_addr}/open-compute/live-tails/{}/t1/ticket",
        InstanceId::generate()
    ))
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        tokio_tungstenite::tungstenite::Error::Http(ref resp) if resp.status() == StatusCode::NOT_FOUND
    ));
    bare_server.abort();
    let _ = bare_server.await;

    let (_temp, _mock, state, account, storage) =
        crate::tests::initialized_worker_http_fixture().await;
    let repository = WorkerRepository::new(storage.db());
    let (created, _) = repository
        .create_worker(account, "ws-worker", RequestId::generate(), 1, 100)
        .unwrap();
    let version_id = VersionId::generate();
    repository
        .insert_staging_version(
            &NewVersion {
                id: version_id,
                instance_id: account,
                worker_id: created.id,
                content_kind: VersionContentKind::Worker,
                artifact_sha256: Some([1; 32]),
                artifact_size: Some(100),
                artifact_schema_version: Some(1),
                main_module: Some("index.js".to_owned()),
                worker_code_sha256: [2; 32],
                compatibility_date: "2026-09-08".to_owned(),
                compatibility_flags: Vec::new(),
                resource_limits: open_compute_storage::worker_repository::EffectiveResourceLimits::standard_defaults(),
                vars: Default::default(),
                secrets: Default::default(),
                request_id: RequestId::generate(),
                now_ms: 2,
            },
            &NewVersionProducts::default(),
            100,
        )
        .unwrap();
    repository.begin_validation(version_id).unwrap();
    repository.mark_ready(version_id, 3).unwrap();
    let worker = repository
        .promote(
            account,
            created.id,
            version_id,
            None,
            RequestId::generate(),
            4,
        )
        .unwrap();
    let settings = repository
        .get_observability_settings(account, worker.id)
        .unwrap();
    let observability = state.worker_api().unwrap().observability().unwrap().clone();
    let store = observability.store().unwrap().clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_state = state.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, signed_router().with_state(server_state)).await;
    });

    // Reject missing subprotocol and wrong instance IDs.
    let err = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/open-compute/tails/{account}/t1/ticket"
    ))
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        tokio_tungstenite::tungstenite::Error::Http(ref resp) if resp.status() == StatusCode::BAD_REQUEST
    ));
    let mut wrong_inst_req = format!(
        "ws://{addr}/open-compute/tails/{}/t1/ticket",
        InstanceId::generate()
    )
    .into_client_request()
    .unwrap();
    wrong_inst_req
        .headers_mut()
        .insert(header::SEC_WEBSOCKET_PROTOCOL, "trace-v1".parse().unwrap());
    let err = tokio_tungstenite::connect_async(wrong_inst_req)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        tokio_tungstenite::tungstenite::Error::Http(ref resp) if resp.status() == StatusCode::NOT_FOUND
    ));
    let err = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/open-compute/live-tails/{}/t1/ticket",
        InstanceId::generate()
    ))
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        tokio_tungstenite::tungstenite::Error::Http(ref resp) if resp.status() == StatusCode::NOT_FOUND
    ));

    let make_tail_req = |tail_url: &str| {
        let parsed = url::Url::parse(tail_url).unwrap();
        let path = parsed
            .path()
            .strip_prefix("/client/v4")
            .unwrap_or(parsed.path());
        let mut req = format!("ws://{addr}{path}").into_client_request().unwrap();
        req.headers_mut()
            .insert(header::SEC_WEBSOCKET_PROTOCOL, "trace-v1".parse().unwrap());
        req
    };
    let make_ingest_body = |collector_event_id: &str| {
        serde_json::to_vec(&serde_json::json!({
            "schemaVersion":1,
            "collectorEventId":collector_event_id,
            "identity":{
                "schemaVersion":1,
                "instanceId":account.to_string(),
                "workerId":worker.id.to_string(),
                "scriptName":worker.name.clone(),
                "versionId":version_id.to_string(),
                "deploymentId":worker.active_deployment_id.unwrap().to_string(),
                "routeGeneration":worker.route_generation,
                "observabilityGeneration":settings.generation,
                "enabled":settings.enabled,
                "logsEnabled":settings.logs_enabled,
                "headSamplingRate":settings.effective_head_sampling_rate(),
                "invocationLogs":settings.invocation_logs,
                "persist":settings.persist
            },
            "items":[{
                "outcome":"ok",
                "cpuTime":1.0,
                "wallTime":2.0,
                "event":{"request":{"method":"GET","headers":{}}},
                "logs":[{"level":"log","message":["ws-hello"]}]
            }]
        }))
        .unwrap()
    };

    // Script Tail: handshake ping/pong + control accept + frame delivery + post-accept ping/pong + unexpected text close.
    let tail = observability
        .create_tail(account, &worker, Vec::new(), RequestId::generate())
        .unwrap();
    let (mut tail_ws, _) = tokio_tungstenite::connect_async(make_tail_req(&tail.url))
        .await
        .unwrap();
    tail_ws
        .send(WsMessage::Ping(vec![1, 2].into()))
        .await
        .unwrap();
    let pong = tokio::time::timeout(Duration::from_secs(2), tail_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(pong, WsMessage::Pong(_)));
    tail_ws.send(WsMessage::Pong(vec![].into())).await.unwrap();
    tail_ws
        .send(WsMessage::Text(r#"{"debug":false}"#.into()))
        .await
        .unwrap();
    // Yield briefly so the server exits the control handshake loop before ingest.
    tokio::time::sleep(Duration::from_millis(50)).await;
    observability
        .ingest(&make_ingest_body("ws-collector-event-1"))
        .unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(2), tail_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(frame, WsMessage::Text(ref text) if text.contains("ws-worker")));
    tail_ws
        .send(WsMessage::Ping(vec![3, 4].into()))
        .await
        .unwrap();
    let pong = tokio::time::timeout(Duration::from_secs(2), tail_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(pong, WsMessage::Pong(_)));
    tail_ws.send(WsMessage::Pong(vec![].into())).await.unwrap();
    tail_ws
        .send(WsMessage::Text("unexpected".into()))
        .await
        .unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(2), tail_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(closed, WsMessage::Close(Some(ref f)) if u16::from(f.code) == close_code::POLICY)
    );

    // Script Tail: debug:true rejected, and revoked session closes connected socket.
    let debug_tail = observability
        .create_tail(account, &worker, Vec::new(), RequestId::generate())
        .unwrap();
    let (mut debug_ws, _) = tokio_tungstenite::connect_async(make_tail_req(&debug_tail.url))
        .await
        .unwrap();
    debug_ws
        .send(WsMessage::Text(r#"{"debug":true}"#.into()))
        .await
        .unwrap();
    let debug_close = tokio::time::timeout(Duration::from_secs(2), debug_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(debug_close, WsMessage::Close(Some(ref f)) if u16::from(f.code) == close_code::POLICY)
    );

    let revoked_tail = observability
        .create_tail(account, &worker, Vec::new(), RequestId::generate())
        .unwrap();
    let (mut revoked_ws, _) = tokio_tungstenite::connect_async(make_tail_req(&revoked_tail.url))
        .await
        .unwrap();
    revoked_ws
        .send(WsMessage::Text(r#"{"debug":false}"#.into()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    observability.revoke_worker_tails(account, worker.id);
    let _ = tokio::time::timeout(Duration::from_secs(2), revoked_ws.next()).await;

    // Live Tail: ping/pong + frame delivery + unexpected text close.
    let live = observability
        .create_live_tail(
            account,
            &worker,
            Combination::And,
            Vec::new(),
            RequestId::generate(),
        )
        .unwrap();
    let live_parsed = url::Url::parse(&live.ws_url).unwrap();
    let live_path = live_parsed
        .path()
        .strip_prefix("/client/v4")
        .unwrap_or(live_parsed.path());
    let (mut live_ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}{live_path}"))
        .await
        .unwrap();
    live_ws.send(WsMessage::Ping(vec![5].into())).await.unwrap();
    let live_pong = tokio::time::timeout(Duration::from_secs(2), live_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(live_pong, WsMessage::Pong(_)));
    live_ws.send(WsMessage::Pong(vec![].into())).await.unwrap();
    observability
        .ingest(&make_ingest_body("ws-collector-event-2"))
        .unwrap();
    let live_frame = tokio::time::timeout(Duration::from_secs(2), live_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(live_frame, WsMessage::Text(ref text) if text.contains("ws-worker")));
    live_ws
        .send(WsMessage::Text("unexpected".into()))
        .await
        .unwrap();
    let live_close = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match live_ws.next().await.unwrap().unwrap() {
                WsMessage::Text(_) => continue,
                other => break other,
            }
        }
    })
    .await
    .unwrap();
    assert!(
        matches!(live_close, WsMessage::Close(Some(ref f)) if u16::from(f.code) == close_code::POLICY),
        "unexpected live tail close frame: {live_close:?}"
    );

    // Live Tail: closing the session from the server terminates the socket.
    let live2 = observability
        .create_live_tail(
            account,
            &worker,
            Combination::And,
            Vec::new(),
            RequestId::generate(),
        )
        .unwrap();
    let live2_url = url::Url::parse(&live2.ws_url).unwrap();
    let live2_path = live2_url
        .path()
        .strip_prefix("/client/v4")
        .unwrap_or(live2_url.path())
        .to_owned();
    let live2_segments = live2_url.path_segments().unwrap().collect::<Vec<_>>();
    let live2_id = live2_segments[live2_segments.len() - 2].to_owned();
    let (mut live2_ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}{live2_path}"))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    observability.close_live_tail(&live2_id);
    let _ = tokio::time::timeout(Duration::from_secs(2), live2_ws.next()).await;

    server.abort();
    let _ = server.await;
    observability.revoke_worker_tails(account, worker.id);
    drop(state);
    drop(observability);
    drop(storage);
    tokio::time::timeout(Duration::from_secs(1), async {
        while Arc::strong_count(&store) > 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(store);
}
