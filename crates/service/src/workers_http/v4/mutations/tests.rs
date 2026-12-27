use super::*;
#[cfg(unix)]
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use open_compute_core::{InstanceId, RequestId, SecretBytes, VersionId};
use open_compute_storage::cron::NewCronConfig;
use open_compute_storage::worker_repository::{
    NewVersion, NewVersionProducts, StoredVersionSecret, VersionContentKind,
    WorkerObservabilitySettings,
};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use tower::ServiceExt as _;

#[tokio::test]
async fn settings_patch_accepts_the_pinned_sdk_multipart_shape() {
    let fields = [
        ("settings[bindings][][type]", "inherit"),
        ("settings[bindings][][name]", "EXISTING"),
        ("settings[bindings][][type]", "plain_text"),
        ("settings[bindings][][name]", "NEW"),
        ("settings[bindings][][text]", "value"),
        ("settings[limits][cpu_ms]", "1234"),
    ];
    let mut body = String::new();
    for (name, value) in fields {
        body.push_str(&format!(
            "--ocd-test\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        ));
    }
    body.push_str("--ocd-test--\r\n");
    let request = Request::builder()
        .header(
            header::CONTENT_TYPE,
            "multipart/form-data; boundary=ocd-test",
        )
        .body(Body::from(body))
        .unwrap();
    let multipart = Multipart::from_request(request, &()).await.unwrap();
    let patch = read_settings_part(multipart).await.unwrap();
    assert_eq!(patch.bindings.as_ref().map(Vec::len), Some(2));
    assert_eq!(patch.bindings.unwrap()[1].name(), "NEW");
    assert_eq!(patch.limits.unwrap().cpu_ms, Some(1234));

    let json_part = Request::builder()
        .header(
            header::CONTENT_TYPE,
            "multipart/form-data; boundary=ocd-test",
        )
        .body(Body::from(
            "--ocd-test\r\nContent-Disposition: form-data; name=\"settings\"; filename=\"settings.json\"\r\nContent-Type: application/json;charset=utf-8\r\n\r\n{\"bindings\":[]}\r\n--ocd-test--\r\n",
        ))
        .unwrap();
    let multipart = Multipart::from_request(json_part, &()).await.unwrap();
    assert_eq!(
        read_settings_part(multipart)
            .await
            .unwrap()
            .bindings
            .as_ref()
            .map(Vec::len),
        Some(0)
    );

    let empty = Request::builder()
        .header(
            header::CONTENT_TYPE,
            "multipart/form-data; boundary=ocd-test",
        )
        .body(Body::from("--ocd-test--\r\n"))
        .unwrap();
    let multipart = Multipart::from_request(empty, &()).await.unwrap();
    assert!(matches!(
        read_settings_part(multipart).await,
        Err(V4Error::InvalidRequest)
    ));
}

#[test]
fn settings_annotations_accept_official_keys_and_byte_limits() {
    let annotations = normalize_patch_annotations(BTreeMap::from([
        ("workers/message".to_owned(), "é".repeat(501)),
        ("workers/tag".to_owned(), "release".to_owned()),
    ]))
    .unwrap();
    assert_eq!(annotations["workers/message"].len(), 1_000);
    assert!(annotations["workers/message"].ends_with('é'));
    assert_eq!(annotations["workers/tag"], "release");

    for invalid in [
        BTreeMap::from([("workers/triggered_by".to_owned(), "api".to_owned())]),
        BTreeMap::from([("workers/tag".to_owned(), "x".repeat(101))]),
        BTreeMap::from([("workers/message".to_owned(), "line\nbreak".to_owned())]),
    ] {
        assert!(matches!(
            normalize_patch_annotations(invalid),
            Err(V4Error::InvalidRequest)
        ));
    }
}

fn observability() -> WorkerObservabilitySettings {
    WorkerObservabilitySettings {
        generation: 1,
        enabled: false,
        head_sampling_rate: None,
        logs_enabled: false,
        logs_head_sampling_rate: None,
        invocation_logs: false,
        persist: false,
        updated_at_ms: 1,
    }
}

#[test]
fn settings_and_secret_validation_cover_supported_and_rejected_shapes() {
    let current = observability();
    let unchanged = merge_observability(&current, None).unwrap();
    assert!(!unchanged.enabled);
    assert_eq!(unchanged.head_sampling_rate, None);

    let patch: ObservabilityPatch = serde_json::from_value(serde_json::json!({
        "enabled": true,
        "head_sampling_rate": 0.5,
        "logs": {
            "enabled": true,
            "head_sampling_rate": 0.25,
            "invocation_logs": true,
            "persist": true,
            "destinations": []
        },
        "traces": {"enabled": false, "persist": false, "destinations": []}
    }))
    .unwrap();
    let merged = merge_observability(&current, Some(patch)).unwrap();
    assert!(merged.enabled);
    assert_eq!(merged.head_sampling_rate, Some(0.5));
    assert_eq!(merged.logs_head_sampling_rate, Some(0.25));
    assert!(merged.logs_enabled && merged.invocation_logs && merged.persist);

    for rate in [None, Some(0.0), Some(0.5), Some(1.0)] {
        assert!(validate_rate(rate, "/rate").is_ok());
    }
    for rate in [Some(-0.1), Some(1.1), Some(f64::NAN), Some(f64::INFINITY)] {
        assert_eq!(
            validate_rate(rate, "/rate"),
            Err(V4Error::InvalidField("/rate"))
        );
    }
    for value in [
        serde_json::json!({"traces":{"enabled":true}}),
        serde_json::json!({"traces":{"persist":true}}),
        serde_json::json!({"traces":{"head_sampling_rate":0.1}}),
        serde_json::json!({"traces":{"destinations":[{}]}}),
        serde_json::json!({"logs":{"destinations":[{}]}}),
    ] {
        let patch: ObservabilityPatch = serde_json::from_value(value).unwrap();
        assert_eq!(
            merge_observability(&current, Some(patch)),
            Err(V4Error::Unsupported)
        );
    }

    let secret: SecretBody = serde_json::from_value(serde_json::json!({
        "name": "TOKEN", "type": "secret_text", "text": "value"
    }))
    .unwrap();
    assert_eq!(secret.text().unwrap().0, "TOKEN");
    for value in [
        serde_json::json!({"name":"TOKEN","type":"secret_key"}),
        serde_json::json!({"name":"TOKEN","type":"plain_text","text":"value"}),
        serde_json::json!({"name":"TOKEN","type":"secret_text"}),
        serde_json::json!({"name":"TOKEN","type":"secret_text","text":"value","format":"raw"}),
        serde_json::json!({"name":"TOKEN","type":"secret_text","text":"value","algorithm":{}}),
        serde_json::json!({"name":"TOKEN","type":"secret_text","text":"value","usages":[]}),
        serde_json::json!({"name":"TOKEN","type":"secret_text","text":"value","key_base64":"eA=="}),
        serde_json::json!({"name":"TOKEN","type":"secret_text","text":"value","key_jwk":{}}),
    ] {
        let body: SecretBody = serde_json::from_value(value).unwrap();
        assert!(body.text().is_err());
    }

    for (query, expected) in [
        (None, Ok(false)),
        (Some(""), Ok(false)),
        (Some("force=true"), Ok(true)),
        (Some("force=false"), Ok(false)),
    ] {
        assert_eq!(delete_force_query(query), expected);
    }
    for query in ["other=true", "force=maybe", "force=true&force=false"] {
        assert_eq!(
            delete_force_query(Some(query)),
            Err(V4Error::InvalidRequest)
        );
    }
    assert_eq!(
        v4_platform_error(V4Error::NotFound).code(),
        ErrorCode::InstanceNotFound
    );
    assert_eq!(
        v4_platform_error(V4Error::Unavailable).code(),
        ErrorCode::PlatformUnavailable
    );
    assert_eq!(
        v4_platform_error(V4Error::Conflict).code(),
        ErrorCode::ConfigInvalid
    );

    let limits_patch: VersionSettingsPatch = serde_json::from_value(serde_json::json!({
        "limits":{"cpu_ms":1234,"subrequests":5678}
    }))
    .unwrap();
    let limits = limits_patch.limits.unwrap();
    assert_eq!(limits.cpu_ms, Some(1234));
    assert_eq!(limits.sub_requests, Some(5678));
    for limits in [
        serde_json::json!(null),
        serde_json::json!({"cpu_ms":null}),
        serde_json::json!({"subrequests":null}),
        serde_json::json!({"cpuMs":1}),
        serde_json::json!({"unknown":1}),
    ] {
        assert!(
            serde_json::from_value::<VersionSettingsPatch>(serde_json::json!({"limits":limits}))
                .is_err()
        );
    }
}

async fn response_json(response: Response) -> serde_json::Value {
    serde_json::from_slice(
        &to_bytes(response.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap()
}

fn request(method: Method, uri: &str, body: Body) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, "Bearer deployer-token")
        .body(body)
        .unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn active_script_management_routes_project_and_mutate_day1_state() {
    let (_temp, _mock, state, account, storage) =
        crate::tests::initialized_worker_http_fixture().await;

    let seeded = seed_script_versions(&storage, account);
    let worker = seeded.worker;
    let version = seeded.version;
    let replacement = seeded.replacement;
    let deployment = seeded.deployment;

    let listener_dir = tempfile::tempdir_in("/tmp").unwrap();
    let listener_path = listener_dir.path().join("runtime.sock");
    let listener = tokio::net::UnixListener::bind(&listener_path).unwrap();
    let port = listener_path.clone();
    let runtime = Router::new()
        .route(
            "/internal/probe",
            axum::routing::post(move |headers: axum::http::HeaderMap| async move {
                assert_eq!(headers["x-open-compute-instance-id"], account.to_string());
                assert_eq!(headers["x-open-compute-worker-id"], worker.id.to_string());
                assert_eq!(
                    headers["x-open-compute-version-id"],
                    replacement.to_string()
                );
                StatusCode::NO_CONTENT
            }),
        )
        .route(
            "/internal/worker-loaders/revoke",
            axum::routing::post(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/internal/admin/cache/purge",
            axum::routing::post(|| async {
                axum::Json(serde_json::json!({ "success": true, "deleted": 0 }))
            }),
        );
    let (shutdown, receiver) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, runtime)
            .with_graceful_shutdown(async {
                let _ = receiver.await;
            })
            .await
            .unwrap();
    });

    let mut transport = crate::runtime_bridge::WorkerdTransport::for_test_endpoint(&port);
    transport.test_generation = Some(open_compute_core::StartupId::generate());
    let mut api = state.worker_api().as_ref().clone();
    api.transport = transport;
    let state = state.with_worker_api(api);

    let authority = crate::cloudflare_v4::accounts::V4InstanceContext::new(account, 1);
    let public_account = authority.public_id().to_owned();
    let app: Router = crate::http::admin_router(
        state
            .with_platform_storage(storage.clone())
            .with_v4_tokens(
                SecretString::new("deployer-token"),
                SecretString::new("read-token"),
            )
            .with_v4_instance_context(authority),
    );
    let prefix = format!("/client/v4/accounts/{public_account}/workers/scripts/settings-worker");

    let deployable = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("{prefix}/versions?deployable=true"))
                .header(header::AUTHORIZATION, "Bearer read-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(deployable.status(), StatusCode::OK);
    assert_eq!(
        response_json(deployable).await["result"]["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    for (page, expected_count) in [(1, 1), (2, 1), (3, 0)] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "{prefix}/versions?deployable=true&per_page=1&page={page}"
                    ))
                    .header(header::AUTHORIZATION, "Bearer read-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(
            body["result"]["items"].as_array().unwrap().len(),
            expected_count
        );
        assert_eq!(body["result_info"]["page"], page);
        assert_eq!(body["result_info"]["total_pages"], 2);
    }

    for (query, body) in [
        (
            "?force=true",
            serde_json::json!({
                "strategy":"percentage",
                "versions":[{"version_id":replacement,"percentage":100}]
            }),
        ),
        (
            "",
            serde_json::json!({
                "strategy":"gradual",
                "versions":[{"version_id":replacement,"percentage":100}]
            }),
        ),
        (
            "",
            serde_json::json!({
                "strategy":"percentage",
                "versions":[{"version_id":replacement,"percentage":100}],
                "annotations":{"other":"invalid"}
            }),
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("{prefix}/deployments{query}"))
                    .header(header::AUTHORIZATION, "Bearer deployer-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(!response.status().is_success());
    }

    let created = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("{prefix}/deployments"))
                .header(header::AUTHORIZATION, "Bearer deployer-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&serde_json::json!({
                        "strategy":"percentage",
                        "versions":[{"version_id":replacement,"percentage":100}],
                        "annotations":{"workers/message":"replacement"}
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = created.status();
    let created = response_json(created).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let created_id = created["result"]["id"].as_str().unwrap().to_owned();
    let retired = app
        .clone()
        .oneshot(request(
            Method::DELETE,
            &format!("{prefix}/deployments/{deployment}"),
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(retired.status(), StatusCode::OK);
    let active = app
        .clone()
        .oneshot(request(
            Method::DELETE,
            &format!("{prefix}/deployments/{created_id}"),
            Body::empty(),
        ))
        .await
        .unwrap();
    assert!(!active.status().is_success());

    for (path, collection_key) in [
        (
            format!("/client/v4/accounts/{public_account}/workers/services/settings-worker"),
            None,
        ),
        (
            format!("/client/v4/accounts/{public_account}/workers/scripts"),
            Some(""),
        ),
        (format!("{prefix}/versions"), Some("items")),
        (format!("{prefix}/versions/{version}"), None),
        (format!("{prefix}/deployments"), Some("deployments")),
        (format!("{prefix}/deployments/{created_id}"), None),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&path)
                    .header(header::AUTHORIZATION, "Bearer read-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let result = response_json(response).await["result"].clone();
        if path.ends_with("/services/settings-worker") {
            assert_eq!(
                result["default_environment"]["script"]["last_deployed_from"],
                "open-compute"
            );
        }
        if path.contains("/versions/") {
            assert_eq!(result["metadata"]["source"], "open-compute");
            assert_eq!(
                result["resources"]["script"]["last_deployed_from"],
                "open-compute"
            );
        }
        match collection_key {
            Some("") => assert!(!result.as_array().unwrap().is_empty()),
            Some(key) => assert!(!result[key].as_array().unwrap().is_empty()),
            None => assert!(result.is_object()),
        }
    }
    let unavailable_download = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&prefix)
                .header(header::AUTHORIZATION, "Bearer read-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(!unavailable_download.status().is_success());

    for path in [
        format!(
            "/client/v4/accounts/{public_account}/open-compute/workers/settings-worker/endpoints"
        ),
        format!("/client/v4/accounts/{public_account}/open-compute/durable-objects"),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&path)
                    .header(header::AUTHORIZATION, "Bearer read-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let result = response_json(response).await["result"].clone();
        if path.ends_with("/durable-objects") {
            assert!(result["items"].is_array());
        } else {
            assert!(result.is_array());
        }
    }
    let missing_namespace = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/client/v4/accounts/{public_account}/open-compute/durable-objects/00000000000000000000000000000000/objects"
                ))
                .header(header::AUTHORIZATION, "Bearer read-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_namespace.status(), StatusCode::NOT_FOUND);

    exercise_settings_and_delete(&app, &prefix, &storage, account, worker.id).await;
    shutdown.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

struct SeededScript {
    worker: WorkerRecord,
    #[cfg(unix)]
    version: VersionId,
    #[cfg(unix)]
    replacement: VersionId,
    #[cfg(unix)]
    deployment: open_compute_core::DeploymentId,
}

fn seed_script_versions(
    storage: &open_compute_storage::PlatformStorage,
    account: InstanceId,
) -> SeededScript {
    let repo = WorkerRepository::new(storage.db());
    let cron = empty_cron_config();
    let worker = repo
        .create_worker(account, "settings-worker", RequestId::generate(), 1, 100)
        .unwrap()
        .0;
    let version = VersionId::generate();
    let revision = uuid::Uuid::now_v7().to_string();
    let envelope = storage
        .crypto()
        .encrypt(
            &SecretBytes::new(b"secret".to_vec()),
            account,
            worker.id,
            version,
            "TOKEN",
            &revision,
        )
        .unwrap();
    let mut secrets = BTreeMap::new();
    secrets.insert(
        "TOKEN".to_owned(),
        StoredVersionSecret {
            name: "TOKEN".to_owned(),
            revision_id: revision,
            envelope,
        },
    );
    repo.insert_staging_version(
        &NewVersion {
            id: version,
            instance_id: account,
            worker_id: worker.id,
            content_kind: VersionContentKind::Worker,
            artifact_sha256: Some([7; 32]),
            artifact_size: Some(1),
            artifact_schema_version: Some(1),
            main_module: Some("index.js".to_owned()),
            worker_code_sha256: [8; 32],
            compatibility_date: "2026-09-08".to_owned(),
            compatibility_flags: vec!["nodejs_compat".to_owned()],
            resource_limits: EffectiveResourceLimits::standard_defaults(),
            vars: BTreeMap::from([
                ("TEXT".to_owned(), br#""hello""#.to_vec()),
                ("JSON".to_owned(), br#"{"ok":true}"#.to_vec()),
            ]),
            secrets,
            request_id: RequestId::generate(),
            now_ms: 2,
        },
        &NewVersionProducts {
            cron: Some(&cron),
            ..NewVersionProducts::default()
        },
        100,
    )
    .unwrap();
    repo.begin_validation(version).unwrap();
    repo.mark_ready(version, 3).unwrap();
    repo.promote(account, worker.id, version, None, RequestId::generate(), 4)
        .unwrap();
    #[cfg(unix)]
    let deployment = repo
        .get_worker(account, worker.id)
        .unwrap()
        .active_deployment_id
        .unwrap();
    let replacement = VersionId::generate();
    let replacement_revision = uuid::Uuid::now_v7().to_string();
    let replacement_envelope = storage
        .crypto()
        .encrypt(
            &SecretBytes::new(b"replacement-secret".to_vec()),
            account,
            worker.id,
            replacement,
            "TOKEN",
            &replacement_revision,
        )
        .unwrap();
    repo.insert_staging_version(
        &NewVersion {
            id: replacement,
            instance_id: account,
            worker_id: worker.id,
            content_kind: VersionContentKind::Worker,
            artifact_sha256: Some([9; 32]),
            artifact_size: Some(1),
            artifact_schema_version: Some(1),
            main_module: Some("index.js".to_owned()),
            worker_code_sha256: [10; 32],
            compatibility_date: "2026-09-08".to_owned(),
            compatibility_flags: vec!["nodejs_compat".to_owned()],
            resource_limits: EffectiveResourceLimits::standard_defaults(),
            vars: BTreeMap::new(),
            secrets: BTreeMap::from([(
                "TOKEN".to_owned(),
                StoredVersionSecret {
                    name: "TOKEN".to_owned(),
                    revision_id: replacement_revision,
                    envelope: replacement_envelope,
                },
            )]),
            request_id: RequestId::generate(),
            now_ms: 5,
        },
        &NewVersionProducts {
            cron: Some(&cron),
            ..NewVersionProducts::default()
        },
        100,
    )
    .unwrap();
    repo.begin_validation(replacement).unwrap();
    repo.mark_ready(replacement, 6).unwrap();

    SeededScript {
        worker,
        #[cfg(unix)]
        version,
        #[cfg(unix)]
        replacement,
        #[cfg(unix)]
        deployment,
    }
}

fn empty_cron_config() -> NewCronConfig {
    let descriptor = serde_json::json!({
        "capabilityVersion": 1,
        "declarations": [],
    });
    NewCronConfig {
        capability_version: 1,
        descriptor_sha256: Sha256::digest(serde_json::to_vec(&descriptor).unwrap()).into(),
        declarations: Vec::new(),
    }
}

#[cfg(unix)]
async fn exercise_settings_and_delete(
    app: &Router,
    prefix: &str,
    storage: &open_compute_storage::PlatformStorage,
    account: InstanceId,
    worker_id: open_compute_core::WorkerId,
) {
    let repo = WorkerRepository::new(storage.db());
    for (suffix, expected) in [
        ("/script-settings", StatusCode::OK),
        ("/settings", StatusCode::OK),
        ("/secrets", StatusCode::OK),
        ("/secrets/TOKEN", StatusCode::OK),
        ("/schedules", StatusCode::OK),
        ("/subdomain", StatusCode::OK),
    ] {
        let response = app
            .clone()
            .oneshot(request(
                Method::GET,
                &format!("{prefix}{suffix}"),
                Body::empty(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "GET {suffix}");
        assert_eq!(
            response_json(response).await["success"],
            expected.is_success()
        );
    }
    let settings = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("{prefix}/settings"),
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(
        response_json(settings).await["result"]["limits"],
        serde_json::json!({"cpu_ms":30000,"subrequests":10000})
    );
    let missing = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("{prefix}/secrets/MISSING"),
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    for body in [
        r#"{"observability":{"enabled":true,"head_sampling_rate":0.5,"logs":{"enabled":true,"head_sampling_rate":0.25,"invocation_logs":true,"persist":true}}}"#,
        r#"{}"#,
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri(format!("{prefix}/script-settings"))
                    .header(header::AUTHORIZATION, "Bearer deployer-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    for body in [
        r#"{"logpush":true}"#,
        r#"{"tags":["unsupported"]}"#,
        r#"{"tail_consumers":[{}]}"#,
        r#"{"observability":{"head_sampling_rate":2}}"#,
        r#"{"observability":{"traces":{"enabled":true}}}"#,
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri(format!("{prefix}/script-settings"))
                    .header(header::AUTHORIZATION, "Bearer deployer-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(!response.status().is_success());
    }

    let bulk_body = r#"{"secrets":{"TOKEN":null},"version_tags":{}}"#;
    for (suffix, body, content_types) in [
        ("/secrets-bulk", bulk_body, &[][..]),
        ("/secrets-bulk", bulk_body, &["text/plain"][..]),
        (
            "/secrets-bulk",
            bulk_body,
            &["application/json-patch+json"][..],
        ),
        (
            "/secrets-bulk",
            bulk_body,
            &["application/json", "application/merge-patch+json"][..],
        ),
        (
            "/script-settings",
            "{}",
            &["application/merge-patch+json"][..],
        ),
    ] {
        let mut request = Request::builder()
            .method(Method::PATCH)
            .uri(format!("{prefix}{suffix}"))
            .header(header::AUTHORIZATION, "Bearer deployer-token");
        for &content_type in content_types {
            request = request.header(header::CONTENT_TYPE, content_type);
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "{suffix}: {content_types:?}"
        );
    }

    for (method, suffix, body, content_type) in [
        (
            Method::POST,
            "/subdomain",
            r#"{"enabled":false}"#,
            "application/json",
        ),
        (
            Method::POST,
            "/subdomain",
            r#"{"enabled":true}"#,
            "application/json",
        ),
        (
            Method::PUT,
            "/secrets",
            r#"{"name":"NEXT","type":"secret_text","text":"value"}"#,
            "application/json",
        ),
        (
            Method::PATCH,
            "/secrets-bulk",
            bulk_body,
            "application/merge-patch+json",
        ),
        (
            Method::PATCH,
            "/secrets-bulk",
            bulk_body,
            "application/json",
        ),
        (
            Method::PUT,
            "/schedules",
            r#"[{"cron":"*/5 * * * *"}]"#,
            "application/json",
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(format!("{prefix}{suffix}"))
                    .header(header::AUTHORIZATION, "Bearer deployer-token")
                    .header(header::CONTENT_TYPE, content_type)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            response.status().is_success() || response.status().is_server_error(),
            "{suffix}: {}",
            response.status()
        );
    }

    let boundary = "settings-boundary";
    let multipart = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"settings\"\r\nContent-Type: application/json\r\n\r\n{{\"compatibility_date\":\"2026-09-08\",\"compatibility_flags\":[\"nodejs_compat\"]}}\r\n--{boundary}--\r\n"
    );
    let patched = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PATCH)
                .uri(format!("{prefix}/settings"))
                .header(header::AUTHORIZATION, "Bearer deployer-token")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(multipart))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(patched.status(), StatusCode::OK);

    for limits in [
        "null",
        r#"{"cpu_ms":null}"#,
        r#"{"subrequests":null}"#,
        r#"{"cpuMs":1}"#,
        r#"{"unknown":1}"#,
        r#"{"cpu_ms":1.5}"#,
        r#"{"cpu_ms":-1}"#,
        r#"{"cpu_ms":0}"#,
        r#"{"cpu_ms":300001}"#,
        r#"{"subrequests":0}"#,
        r#"{"subrequests":10000001}"#,
    ] {
        let multipart = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"settings\"\r\nContent-Type: application/json\r\n\r\n{{\"limits\":{limits}}}\r\n--{boundary}--\r\n"
        );
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri(format!("{prefix}/settings"))
                    .header(header::AUTHORIZATION, "Bearer deployer-token")
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(multipart))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let envelope = response_json(response).await;
        assert_eq!(envelope["success"], false);
        assert!(!envelope["errors"].as_array().unwrap().is_empty());
    }

    let response = app
        .clone()
        .oneshot(request(
            Method::DELETE,
            &format!("{prefix}?force=invalid"),
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let deleted_subdomain = app
        .clone()
        .oneshot(request(
            Method::DELETE,
            &format!("{prefix}/subdomain"),
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(deleted_subdomain.status(), StatusCode::OK);

    let deleted = app
        .clone()
        .oneshot(request(Method::DELETE, prefix, Body::empty()))
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    assert!(
        repo.get_worker(account, worker_id)
            .unwrap()
            .deleted_at_ms
            .is_some()
    );
}

#[tokio::test]
async fn beta_worker_delete_resolves_public_identity_and_enforces_authority() {
    let (_temp, _mock, state, account, storage) =
        crate::tests::initialized_worker_http_fixture().await;
    let seeded = seed_script_versions(&storage, account);
    let authority = crate::cloudflare_v4::accounts::V4InstanceContext::new(account, 1);
    let public_account = authority.public_id().to_owned();
    let worker_tag = authority.public_worker_tag(seeded.worker.id);
    let prefix = format!(
        "/client/v4/accounts/{}/workers/workers/{worker_tag}",
        authority.public_id()
    );
    let app = crate::http::admin_router(
        state
            .with_platform_storage(storage.clone())
            .with_v4_tokens(
                SecretString::new("deployer-token"),
                SecretString::new("read-token"),
            )
            .with_v4_instance_context(authority),
    );
    for (uri, token, expected) in [
        (prefix.clone(), "read-token", StatusCode::FORBIDDEN),
        (
            format!("{prefix}?force=invalid"),
            "deployer-token",
            StatusCode::BAD_REQUEST,
        ),
        (
            prefix.replace(&worker_tag, "missing-worker"),
            "deployer-token",
            StatusCode::NOT_FOUND,
        ),
        (
            prefix.replace(
                &format!("/accounts/{public_account}/"),
                "/accounts/foreign-account/",
            ),
            "deployer-token",
            StatusCode::NOT_FOUND,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(uri)
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        assert!(
            WorkerRepository::new(storage.db())
                .get_worker(account, seeded.worker.id)
                .unwrap()
                .deleted_at_ms
                .is_none()
        );
    }
    let deleted = app
        .clone()
        .oneshot(request(
            Method::DELETE,
            &format!("{prefix}?force=true"),
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    assert!(
        WorkerRepository::new(storage.db())
            .get_worker(account, seeded.worker.id)
            .unwrap()
            .deleted_at_ms
            .is_some()
    );
    let missing = app
        .oneshot(request(Method::GET, &prefix, Body::empty()))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

#[cfg(unix)]
mod completed_request_delete;
#[cfg(unix)]
mod workflow_delete;

#[tokio::test]
async fn upload_rejects_binding_environment_with_the_public_invalid_request_code() {
    let (_temp, _mock, state, account, _storage) =
        crate::tests::initialized_worker_http_fixture().await;
    let authority = crate::cloudflare_v4::accounts::V4InstanceContext::new(account, 1);
    let uri = format!(
        "/client/v4/accounts/{}/workers/scripts/site",
        authority.public_id()
    );
    let app = crate::http::admin_router(state.with_v4_instance_context(authority));
    for binding in [
        serde_json::json!({"type":"service","name":"SERVICE","service":"target"}),
        serde_json::json!({"type":"durable_object_namespace","name":"OBJECT","class_name":"Object"}),
    ] {
        for environment in [serde_json::json!("preview"), serde_json::Value::Null] {
            let mut binding = binding.clone();
            binding["environment"] = environment;
            let metadata = serde_json::json!({
                "main_module":"index.js",
                "compatibility_date":"2026-09-08",
                "bindings":[binding]
            });
            let body = format!(
                "--fixed\r\nContent-Disposition: form-data; name=\"metadata\"\r\nContent-Type: application/json\r\n\r\n{metadata}\r\n--fixed\r\nContent-Disposition: form-data; name=\"index.js\"; filename=\"index.js\"\r\nContent-Type: application/javascript+module\r\n\r\nexport default {{}};\r\n--fixed--\r\n"
            );
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::PUT)
                        .uri(&uri)
                        .header(header::AUTHORIZATION, "Bearer admin-token")
                        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=fixed")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(
                response_json(response).await["errors"][0]["code"],
                9_100_003
            );
        }
    }
}
