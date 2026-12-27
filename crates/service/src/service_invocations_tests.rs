use super::*;
use crate::local_extensions::LocalExtensionRegistry;
use open_compute_core::clock::SystemClock;
use open_compute_core::config::DataConfig;
use open_compute_core::{InstanceId, RequestId, WorkerId};
use open_compute_storage::PlatformStorage;
use open_compute_storage::services::{NewVersionService, ServiceTarget};
use open_compute_storage::worker_repository::{
    NewVersion, NewVersionProducts, VersionContentKind, WorkerRepository,
};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;

struct Fixture {
    storage: Arc<PlatformStorage>,
    caller_worker: WorkerId,
    caller_version: VersionId,
    target_version: VersionId,
    caller_digest: [u8; 32],
    target_digest: [u8; 32],
    caller_props: serde_json::Value,
    _temp: tempfile::TempDir,
}

fn fixture() -> Fixture {
    fixture_with_corrupt_props(false)
}

fn fixture_with_corrupt_props(corrupt_props: bool) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let storage = Arc::new(
        PlatformStorage::bootstrap(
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
        .unwrap(),
    );
    let account = storage.identity().instance_id;
    let request = RequestId::generate();
    let repo = WorkerRepository::new(storage.db());
    let caller = repo
        .create_worker(account, "registry-caller", request, 1, 1_000)
        .unwrap()
        .0;
    let target = repo
        .create_worker(account, "registry-target", request, 2, 1_000)
        .unwrap()
        .0;
    let target_identity = ServiceTarget::Worker {
        worker_id: target.id,
    };
    let target_descriptor =
        ServiceDescriptor::new("SELF".to_owned(), target_identity.clone(), None, None).unwrap();
    let target_digest = target_descriptor.sha256().unwrap();
    let target_version = insert_ready(
        repo,
        account,
        target.id,
        [2; 32],
        &[NewVersionService {
            binding_name: "SELF".to_owned(),
            target: target_identity.clone(),
            entrypoint: None,
            props_json: None,
            descriptor_sha256: target_digest,
        }],
        request,
        3,
    );
    repo.promote(account, target.id, target_version, None, request, 5)
        .unwrap();
    let caller_props = serde_json::json!({
        "constructor": {"enabled": true},
        "z": [1, {"__proto__": "ordinary JSON data"}],
    });
    let caller_descriptor = ServiceDescriptor::new(
        "TARGET".to_owned(),
        target_identity.clone(),
        None,
        Some(caller_props.clone()),
    )
    .unwrap();
    let caller_digest = caller_descriptor.sha256().unwrap();
    let caller_props_json = if corrupt_props {
        br#"{"z":[1,{"__proto__":"ordinary JSON data"}],"constructor":{"enabled":true}}"#.to_vec()
    } else {
        serde_json::to_vec(caller_descriptor.props.as_ref().unwrap()).unwrap()
    };
    let caller_version = insert_ready(
        repo,
        account,
        caller.id,
        [3; 32],
        &[NewVersionService {
            binding_name: "TARGET".to_owned(),
            target: target_identity,
            entrypoint: None,
            props_json: Some(caller_props_json),
            descriptor_sha256: caller_digest,
        }],
        request,
        6,
    );
    repo.promote(account, caller.id, caller_version, None, request, 8)
        .unwrap();
    Fixture {
        _temp: temp,
        storage,
        caller_worker: caller.id,
        caller_version,
        target_version,
        caller_digest,
        target_digest,
        caller_props,
    }
}

fn insert_ready(
    repo: WorkerRepository<'_>,
    account: InstanceId,
    worker: WorkerId,
    worker_digest: [u8; 32],
    services: &[NewVersionService],
    request: RequestId,
    now_ms: i64,
) -> VersionId {
    let version = VersionId::generate();
    repo.insert_staging_version(
        &NewVersion {
            id: version,
            instance_id: account,
            worker_id: worker,
            content_kind: VersionContentKind::Worker,
            artifact_sha256: Some(worker_digest),
            artifact_size: Some(1),
            artifact_schema_version: Some(1),
            main_module: Some("index.js".to_owned()),
            worker_code_sha256: worker_digest,
            compatibility_date: "2026-09-08".into(),
            compatibility_flags: Vec::new(),
            resource_limits:
                open_compute_storage::worker_repository::EffectiveResourceLimits::standard_defaults(
                ),
            vars: BTreeMap::new(),
            secrets: BTreeMap::new(),
            request_id: request,
            now_ms,
        },
        &NewVersionProducts {
            services,
            ..NewVersionProducts::default()
        },
        1_000,
    )
    .unwrap();
    repo.begin_validation(version).unwrap();
    repo.mark_ready(version, now_ms + 1).unwrap();
    version
}

fn resolve_request(
    version: VersionId,
    binding_name: &str,
    digest: [u8; 32],
    parent_frame: Option<String>,
) -> ServiceResolveRequest {
    ServiceResolveRequest {
        caller_version_id: version,
        binding_name: binding_name.to_owned(),
        descriptor_sha256: hex::encode(digest),
        parent_frame,
        operation: ServiceOperation::Rpc,
    }
}

fn connect_request(
    version: VersionId,
    binding_name: &str,
    digest: [u8; 32],
) -> ServiceResolveRequest {
    ServiceResolveRequest {
        operation: ServiceOperation::Connect,
        ..resolve_request(version, binding_name, digest, None)
    }
}

fn fetch_request(
    version: VersionId,
    binding_name: &str,
    digest: [u8; 32],
) -> ServiceResolveRequest {
    ServiceResolveRequest {
        operation: ServiceOperation::DefaultFetch,
        ..resolve_request(version, binding_name, digest, None)
    }
}

#[test]
fn admission_delivers_canonical_arbitrary_json_props() {
    let fixture = fixture();
    let pins = VersionPins::new();
    let registry = ServiceInvocationRegistry::new(fixture.storage, pins.clone());
    let admission = registry
        .resolve(&resolve_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
            None,
        ))
        .unwrap();
    assert_eq!(pins.active_deployments().len(), 1);
    let ServiceTargetPayload::Worker { props, .. } = &admission.target else {
        panic!("expected Worker target");
    };
    assert_eq!(props, &Some(fixture.caller_props));
    registry
        .complete(&ServiceReleaseRequest {
            handle: admission.handle,
        })
        .unwrap();
    registry
        .complete_root(&ServiceRootCompleteRequest {
            frame: admission.caller_frame,
        })
        .unwrap();
    assert_eq!(pins.count(fixture.caller_version), 0);
    assert_eq!(pins.count(fixture.target_version), 0);
    assert!(pins.active_deployments().is_empty());
}

#[test]
fn extension_admission_reuses_only_the_current_generation_session() {
    let fixture = fixture();
    let account = fixture.storage.identity().instance_id;
    let request = RequestId::generate();
    let repo = WorkerRepository::new(fixture.storage.db());
    let caller = repo
        .create_worker(account, "extension-caller", request, 20, 1_000)
        .unwrap()
        .0;
    let target = ServiceTarget::Extension {
        name: "local-files".to_owned(),
        policy_revision: hex::encode(Sha256::digest(
            [
                b"facade.js".as_slice(),
                b"export default {};".as_slice(),
                hex::encode(Sha256::digest(b"provider")).as_bytes(),
            ]
            .concat(),
        )),
    };
    let descriptor =
        ServiceDescriptor::new("FILES".to_owned(), target.clone(), None, None).unwrap();
    let digest = descriptor.sha256().unwrap();
    let caller_version = insert_ready(
        repo,
        account,
        caller.id,
        [4; 32],
        &[NewVersionService {
            binding_name: "FILES".to_owned(),
            target,
            entrypoint: None,
            props_json: None,
            descriptor_sha256: digest,
        }],
        request,
        21,
    );
    repo.promote(account, caller.id, caller_version, None, request, 23)
        .unwrap();

    let extension_dir = fixture._temp.path().join("extension");
    fs::create_dir(&extension_dir).unwrap();
    fs::write(
        extension_dir.join("extension.toml"),
        "[worker]\nmain = 'facade.js'\n[native]\nexecutable = 'provider'\n",
    )
    .unwrap();
    fs::write(extension_dir.join("facade.js"), "export default {};").unwrap();
    let provider = extension_dir.join("provider");
    fs::write(&provider, "provider").unwrap();
    let mut permissions = fs::metadata(&provider).unwrap().permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(&provider, permissions).unwrap();
    let extensions = Arc::new(
        LocalExtensionRegistry::load(
            &BTreeMap::from([(
                "local-files".to_owned(),
                open_compute_core::LocalExtensionConfig {
                    path: extension_dir,
                },
            )]),
            &BTreeMap::new(),
        )
        .unwrap(),
    );
    let other = self::fixture();
    let other_registry = ServiceInvocationRegistry::new(other.storage, VersionPins::new())
        .with_local_extensions(extensions.clone());

    let registry = ServiceInvocationRegistry::new(fixture.storage, VersionPins::new())
        .with_local_extensions(extensions);

    let first = registry
        .resolve(&resolve_request(caller_version, "FILES", digest, None))
        .unwrap();
    let second = registry
        .resolve(&resolve_request(caller_version, "FILES", digest, None))
        .unwrap();
    let ServiceTargetPayload::Extension {
        session_identity: first_identity,
        ..
    } = first.target
    else {
        panic!("expected extension target");
    };
    let ServiceTargetPayload::Extension {
        session_identity: second_identity,
        ..
    } = second.target
    else {
        panic!("expected extension target");
    };
    assert_eq!(first_identity, second_identity);
    assert!(
        other_registry
            .extension_for_session(&first_identity)
            .is_none()
    );
    assert_eq!(
        registry.extension_for_session(&first_identity).as_deref(),
        Some("local-files")
    );

    registry.clear_after_child_exit(open_compute_core::StartupId::generate());
    assert!(registry.extension_for_session(&first_identity).is_none());
    let third = registry
        .resolve(&resolve_request(caller_version, "FILES", digest, None))
        .unwrap();
    let ServiceTargetPayload::Extension {
        session_identity: third_identity,
        ..
    } = third.target
    else {
        panic!("expected extension target");
    };
    assert_ne!(first_identity, third_identity);

    let mut inner = registry
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    inner.extension_session_by_binding.clear();
    while inner.extension_sessions.len() < MAX_EXTENSION_SESSIONS {
        let index = inner.extension_sessions.len();
        inner.extension_sessions.insert(
            format!("filled-{index}"),
            ExtensionSession {
                name: "local-files".to_owned(),
            },
        );
    }
    drop(inner);
    let counts_before_limit = registry.counts();
    assert_eq!(
        registry
            .resolve(&resolve_request(caller_version, "FILES", digest, None))
            .unwrap_err()
            .code(),
        ErrorCode::ServiceLimitExceeded
    );
    assert_eq!(registry.counts(), counts_before_limit);
}

#[test]
fn private_http_admission_rechecks_grants_reuses_sessions_and_allows_only_fetch() {
    let fixture = fixture();
    let account = fixture.storage.identity().instance_id;
    let config = open_compute_core::PrivateHttpServiceConfig {
        scheme: "http".to_owned(),
        host: "127.0.0.1".to_owned(),
        port: 8080,
        path_prefixes: vec!["/v1".to_owned()],
        methods: ["POST".to_owned()].into_iter().collect(),
        credential_header: None,
        credential: None,
        allow: vec![open_compute_core::PrivateHttpGrant {
            account_id: account,
            worker_id: fixture.caller_worker,
            version_id: None,
            entrypoint: None,
        }],
    };
    let extensions = Arc::new(
        LocalExtensionRegistry::load(
            &BTreeMap::new(),
            &BTreeMap::from([("inventory".to_owned(), config)]),
        )
        .unwrap(),
    );
    let policy_revision = extensions
        .private_http_by_name("inventory")
        .unwrap()
        .policy_revision
        .clone();
    let target = ServiceTarget::Extension {
        name: "inventory".to_owned(),
        policy_revision,
    };
    let descriptor =
        ServiceDescriptor::new("INVENTORY".to_owned(), target.clone(), None, None).unwrap();
    let digest = descriptor.sha256().unwrap();
    let request = RequestId::generate();
    let version = insert_ready(
        WorkerRepository::new(fixture.storage.db()),
        account,
        fixture.caller_worker,
        [8; 32],
        &[NewVersionService {
            binding_name: "INVENTORY".to_owned(),
            target,
            entrypoint: None,
            props_json: None,
            descriptor_sha256: digest,
        }],
        request,
        30,
    );
    let registry = ServiceInvocationRegistry::new(fixture.storage, VersionPins::new())
        .with_local_extensions(extensions);

    let first = registry
        .resolve(&fetch_request(version, "INVENTORY", digest))
        .unwrap();
    let second = registry
        .resolve(&fetch_request(version, "INVENTORY", digest))
        .unwrap();
    let ServiceTargetPayload::PrivateHttp {
        session_identity: first_identity,
    } = first.target
    else {
        panic!("expected private HTTP target");
    };
    let ServiceTargetPayload::PrivateHttp {
        session_identity: second_identity,
    } = second.target
    else {
        panic!("expected private HTTP target");
    };
    assert_eq!(first_identity, second_identity);
    assert!(registry.private_http_for_session(&first_identity).is_some());
    assert_eq!(
        registry
            .resolve(&resolve_request(version, "INVENTORY", digest, None))
            .unwrap_err()
            .code(),
        ErrorCode::ServiceBindingDenied
    );
    registry.clear_after_child_exit(open_compute_core::StartupId::generate());
    assert!(registry.private_http_for_session(&first_identity).is_none());
}

#[test]
fn admission_rejects_noncanonical_persisted_props_without_leaking_pins() {
    let fixture = fixture_with_corrupt_props(true);
    let pins = VersionPins::new();
    let registry = ServiceInvocationRegistry::new(fixture.storage, pins.clone());
    assert_eq!(
        registry
            .resolve(&resolve_request(
                fixture.caller_version,
                "TARGET",
                fixture.caller_digest,
                None,
            ))
            .unwrap_err()
            .code(),
        ErrorCode::ServiceBindingDenied
    );
    assert_eq!(registry.counts(), (0, 0, 0));
    assert_eq!(pins.count(fixture.caller_version), 0);
    assert_eq!(pins.count(fixture.target_version), 0);
}

#[test]
fn connect_finalize_is_atomic_idempotent_and_releases_both_version_pins() {
    let fixture = fixture();
    let pins = VersionPins::new();
    let registry = ServiceInvocationRegistry::new(fixture.storage, pins.clone());
    let admission = registry
        .resolve(&connect_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
        ))
        .unwrap();
    let finalize = ServiceConnectFinalizeRequest {
        handle: admission.handle,
        caller_frame: admission.caller_frame,
    };
    assert_eq!(registry.counts(), (1, 1, 0));
    assert_eq!(pins.count(fixture.caller_version), 1);
    assert_eq!(pins.count(fixture.target_version), 1);

    registry.finalize_connect(&finalize).unwrap();
    registry.finalize_connect(&finalize).unwrap();

    assert_eq!(registry.counts(), (0, 0, 0));
    assert_eq!(pins.count(fixture.caller_version), 0);
    assert_eq!(pins.count(fixture.target_version), 0);
}

#[test]
fn connect_finalize_rejects_a_non_connect_operation_without_releasing_it() {
    let fixture = fixture();
    let pins = VersionPins::new();
    let registry = ServiceInvocationRegistry::new(fixture.storage, pins.clone());
    let admission = registry
        .resolve(&resolve_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
            None,
        ))
        .unwrap();
    assert_eq!(
        registry
            .finalize_connect(&ServiceConnectFinalizeRequest {
                handle: admission.handle.clone(),
                caller_frame: admission.caller_frame.clone(),
            })
            .unwrap_err()
            .code(),
        ErrorCode::ServiceBindingDenied
    );
    assert_eq!(registry.counts(), (1, 1, 0));
    registry
        .complete(&ServiceReleaseRequest {
            handle: admission.handle,
        })
        .unwrap();
    registry
        .complete_root(&ServiceRootCompleteRequest {
            frame: admission.caller_frame,
        })
        .unwrap();
    assert_eq!(pins.count(fixture.caller_version), 0);
    assert_eq!(pins.count(fixture.target_version), 0);
}

#[test]
fn connect_finalize_rejects_a_caller_frame_from_another_root() {
    let fixture = fixture();
    let pins = VersionPins::new();
    let registry = ServiceInvocationRegistry::new(fixture.storage, pins.clone());
    let first = registry
        .resolve(&connect_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
        ))
        .unwrap();
    let second = registry
        .resolve(&connect_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
        ))
        .unwrap();

    assert_eq!(
        registry
            .finalize_connect(&ServiceConnectFinalizeRequest {
                handle: first.handle.clone(),
                caller_frame: second.caller_frame.clone(),
            })
            .unwrap_err()
            .code(),
        ErrorCode::ServiceBindingDenied
    );
    assert_eq!(registry.counts(), (2, 2, 0));
    assert_eq!(pins.count(fixture.caller_version), 2);
    assert_eq!(pins.count(fixture.target_version), 2);

    for admission in [first, second] {
        registry
            .finalize_connect(&ServiceConnectFinalizeRequest {
                handle: admission.handle,
                caller_frame: admission.caller_frame,
            })
            .unwrap();
    }
    assert_eq!(registry.counts(), (0, 0, 0));
    assert_eq!(pins.count(fixture.caller_version), 0);
    assert_eq!(pins.count(fixture.target_version), 0);
}

#[tokio::test]
async fn deadline_reaper_releases_an_unfinalized_connect_without_another_request() {
    let fixture = fixture();
    let pins = VersionPins::new();
    let registry = ServiceInvocationRegistry::with_deadline(
        fixture.storage,
        pins.clone(),
        Duration::from_millis(5),
    );
    let admission = registry
        .resolve(&connect_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
        ))
        .unwrap();
    registry
        .retain(&ServiceRetainRequest {
            handle: admission.handle,
            owner: RetentionOwner::Target,
        })
        .unwrap();
    assert_eq!(registry.counts(), (1, 1, 1));

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let reaper_registry = registry.clone();
    let reaper = tokio::spawn(async move {
        reaper_registry
            .reap_deadlines_until_shutdown(Duration::from_millis(1), async move {
                let _ = shutdown_rx.await;
            })
            .await;
    });
    tokio::time::timeout(Duration::from_secs(1), async {
        while registry.counts() != (0, 0, 0) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();

    assert_eq!(pins.count(fixture.caller_version), 0);
    assert_eq!(pins.count(fixture.target_version), 0);
    let _ = shutdown_tx.send(());
    reaper.await.unwrap();
}

#[tokio::test]
async fn active_websocket_handoff_survives_deadline_and_releases_pins_on_drop() {
    let fixture = fixture();
    let pins = VersionPins::new();
    let registry = ServiceInvocationRegistry::with_deadline(
        fixture.storage,
        pins.clone(),
        Duration::from_millis(5),
    );
    let admission = registry
        .resolve(&fetch_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
        ))
        .unwrap();
    let lease = registry
        .activate_websocket_handoffs(std::slice::from_ref(&admission.handle))
        .unwrap();
    registry
        .complete_root(&ServiceRootCompleteRequest {
            frame: admission.caller_frame,
        })
        .unwrap();

    tokio::time::sleep(Duration::from_millis(10)).await;
    registry.reap_expired();
    assert_eq!(registry.counts(), (1, 1, 0));
    assert_eq!(pins.count(fixture.caller_version), 1);
    assert_eq!(pins.count(fixture.target_version), 1);

    drop(lease);
    assert_eq!(registry.counts(), (0, 0, 0));
    assert_eq!(pins.count(fixture.caller_version), 0);
    assert_eq!(pins.count(fixture.target_version), 0);
}

#[tokio::test]
async fn private_websocket_handoff_body_keeps_pins_until_caller_disconnects() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use http_body_util::BodyExt as _;

    let fixture = fixture();
    let pins = VersionPins::new();
    let registry = ServiceInvocationRegistry::with_deadline(
        fixture.storage,
        pins.clone(),
        Duration::from_millis(50),
    );

    let admission = registry
        .resolve(&fetch_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
        ))
        .unwrap();
    let request = Request::builder()
        .method("POST")
        .uri("/internal/services/v1/websocket/handoff")
        .body(Body::from(
            serde_json::to_vec(&serde_json::json!({ "handles": [admission.handle] })).unwrap(),
        ))
        .unwrap();
    let response =
        crate::binding_backend::handle_service_invocation(&registry, None, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "application/octet-stream"
    );
    registry
        .complete_root(&ServiceRootCompleteRequest {
            frame: admission.caller_frame,
        })
        .unwrap();
    let mut body = response.into_body();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), body.frame())
            .await
            .is_err()
    );
    registry.reap_expired();
    assert_eq!(registry.counts(), (1, 1, 0));
    assert_eq!(pins.count(fixture.caller_version), 1);
    assert_eq!(pins.count(fixture.target_version), 1);

    drop(body);
    assert_eq!(registry.counts(), (0, 0, 0));
    assert_eq!(pins.count(fixture.caller_version), 0);
    assert_eq!(pins.count(fixture.target_version), 0);
}

#[tokio::test]
async fn private_websocket_handoff_peer_disconnect_drops_the_pending_http_body() {
    use axum::body::Body;
    use axum::http::Request;
    use axum::{Router, routing::post};

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let fixture = fixture();
    let pins = VersionPins::new();
    let registry = ServiceInvocationRegistry::with_deadline(
        fixture.storage,
        pins.clone(),
        Duration::from_secs(1),
    );

    let admission = registry
        .resolve(&fetch_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
        ))
        .unwrap();
    let listener_dir = tempfile::tempdir_in("/tmp").unwrap();
    let mut listener =
        crate::binding_backend::bind_binding_backend(&listener_dir.path().join("backend.sock"))
            .await
            .unwrap();
    let address = listener.path().to_owned();
    let server_registry = registry.clone();
    let app = Router::new().route(
        "/internal/services/v1/websocket/handoff",
        post(move |request: Request<Body>| {
            let registry = server_registry.clone();

            async move {
                crate::binding_backend::handle_service_invocation(&registry, None, request).await
            }
        }),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener.take_listener().unwrap(), app)
            .await
            .unwrap();
    });
    let mut peer = tokio::net::UnixStream::connect(&address).await.unwrap();
    let payload =
        serde_json::to_string(&serde_json::json!({ "handles": [admission.handle] })).unwrap();
    peer.write_all(
        format!(
            "POST /internal/services/v1/websocket/handoff HTTP/1.1\r\nHost: runtime\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
            payload.len(),
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let headers = tokio::time::timeout(Duration::from_secs(2), async {
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") {
            assert!(headers.len() < 8 * 1024);
            headers.push(peer.read_u8().await.unwrap());
        }
        String::from_utf8(headers).unwrap()
    })
    .await
    .unwrap();
    assert!(headers.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(headers.contains("content-type: application/octet-stream\r\n"));
    registry
        .complete_root(&ServiceRootCompleteRequest {
            frame: admission.caller_frame,
        })
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(1100), peer.read_u8())
            .await
            .is_err()
    );
    registry.reap_expired();
    assert_eq!(registry.counts(), (1, 1, 0));
    assert_eq!(pins.count(fixture.caller_version), 1);
    assert_eq!(pins.count(fixture.target_version), 1);
    drop(peer);
    let released = tokio::time::timeout(Duration::from_secs(2), async {
        while registry.counts() != (0, 0, 0) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    released.unwrap();
    assert_eq!(pins.count(fixture.caller_version), 0);
    assert_eq!(pins.count(fixture.target_version), 0);
}

#[tokio::test]
async fn private_websocket_handoff_rejects_bad_handles_without_mutation() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};

    let fixture = fixture();
    let registry = ServiceInvocationRegistry::new(fixture.storage, VersionPins::new());

    let fetch = registry
        .resolve(&fetch_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
        ))
        .unwrap();
    let rpc = registry
        .resolve(&resolve_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
            None,
        ))
        .unwrap();
    let make_request = |bytes| {
        Request::builder()
            .method("POST")
            .uri("/internal/services/v1/websocket/handoff")
            .body(Body::from(bytes))
            .unwrap()
    };
    for (payload, status) in [
        (serde_json::json!({}), StatusCode::BAD_REQUEST),
        (
            serde_json::json!({ "handles": [fetch.handle], "extra": true }),
            StatusCode::BAD_REQUEST,
        ),
        (serde_json::json!({ "handles": [] }), StatusCode::FORBIDDEN),
        (
            serde_json::json!({ "handles": ["not-a-uuid"] }),
            StatusCode::FORBIDDEN,
        ),
        (
            serde_json::json!({ "handles": [fetch.handle, fetch.handle] }),
            StatusCode::FORBIDDEN,
        ),
        (
            serde_json::json!({ "handles": [fetch.handle, rpc.handle] }),
            StatusCode::FORBIDDEN,
        ),
    ] {
        let response = crate::binding_backend::handle_service_invocation(
            &registry,
            None,
            make_request(serde_json::to_vec(&payload).unwrap()),
        )
        .await;
        assert_eq!(response.status(), status);
        assert_eq!(registry.counts(), (2, 2, 0));
    }
    let oversized = crate::binding_backend::handle_service_invocation(
        &registry,
        None,
        make_request(vec![b'x'; 16 * 1024 + 1]),
    )
    .await;
    assert_eq!(oversized.status(), StatusCode::BAD_REQUEST);
    assert_eq!(registry.counts(), (2, 2, 0));
    for admission in [fetch, rpc] {
        registry
            .complete(&ServiceReleaseRequest {
                handle: admission.handle,
            })
            .unwrap();
        registry
            .complete_root(&ServiceRootCompleteRequest {
                frame: admission.caller_frame,
            })
            .unwrap();
    }
    assert_eq!(registry.counts(), (0, 0, 0));
}

#[test]
fn websocket_handoff_rejects_duplicates_and_non_fetch_operations_atomically() {
    let fixture = fixture();
    let registry = ServiceInvocationRegistry::new(fixture.storage, VersionPins::new());
    let fetch = registry
        .resolve(&fetch_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
        ))
        .unwrap();
    assert_eq!(
        registry
            .activate_websocket_handoffs(&[fetch.handle.clone(), fetch.handle.clone()])
            .unwrap_err()
            .code(),
        ErrorCode::ServiceBindingDenied
    );
    let rpc = registry
        .resolve(&resolve_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
            None,
        ))
        .unwrap();
    assert_eq!(
        registry
            .activate_websocket_handoffs(std::slice::from_ref(&rpc.handle))
            .unwrap_err()
            .code(),
        ErrorCode::ServiceBindingDenied
    );
    let lease = registry
        .activate_websocket_handoffs(std::slice::from_ref(&fetch.handle))
        .unwrap();
    assert_eq!(registry.counts(), (2, 2, 0));
    drop(lease);
    registry
        .complete(&ServiceReleaseRequest { handle: rpc.handle })
        .unwrap();
    for frame in [fetch.caller_frame, rpc.caller_frame] {
        registry
            .complete_root(&ServiceRootCompleteRequest { frame })
            .unwrap();
    }
    assert_eq!(registry.counts(), (0, 0, 0));
}

#[test]
fn returned_capability_holds_both_root_and_target_until_native_release() {
    let fixture = fixture();
    let pins = VersionPins::new();
    let registry = ServiceInvocationRegistry::new(fixture.storage, pins.clone());
    let admission = registry
        .resolve(&resolve_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
            None,
        ))
        .unwrap();
    assert_eq!(pins.count(fixture.caller_version), 1);
    assert_eq!(pins.count(fixture.target_version), 1);
    let retention = registry
        .retain(&ServiceRetainRequest {
            handle: admission.handle.clone(),
            owner: RetentionOwner::Target,
        })
        .unwrap();
    registry
        .complete(&ServiceReleaseRequest {
            handle: admission.handle,
        })
        .unwrap();
    registry
        .complete_root(&ServiceRootCompleteRequest {
            frame: admission.caller_frame,
        })
        .unwrap();
    assert_eq!(registry.counts(), (1, 0, 1));
    let capability = registry
        .begin_capability(&CapabilityBeginRequest {
            retention: retention.clone(),
            parent_frame: None,
        })
        .unwrap();
    registry
        .complete(&ServiceReleaseRequest {
            handle: capability.handle,
        })
        .unwrap();
    registry
        .release(&ServiceReleaseRequest { handle: retention })
        .unwrap();
    assert_eq!(registry.counts(), (0, 0, 0));
    assert_eq!(pins.count(fixture.caller_version), 0);
    assert_eq!(pins.count(fixture.target_version), 0);
}

#[test]
fn recursive_self_calls_share_one_depth_budget_and_reject_the_seventeenth_hop() {
    let fixture = fixture();
    let registry = ServiceInvocationRegistry::new(fixture.storage, VersionPins::new());
    let first = registry
        .resolve(&resolve_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
            None,
        ))
        .unwrap();
    let mut handles = vec![first.handle.clone()];
    let mut parent = first.frame.clone();
    for _ in 1..MAX_DEPTH {
        let admission = registry
            .resolve(&resolve_request(
                fixture.target_version,
                "SELF",
                fixture.target_digest,
                Some(parent),
            ))
            .unwrap();
        parent = admission.frame;
        handles.push(admission.handle);
    }
    assert_eq!(
        registry
            .resolve(&resolve_request(
                fixture.target_version,
                "SELF",
                fixture.target_digest,
                Some(parent),
            ))
            .unwrap_err()
            .code(),
        ErrorCode::ServiceLimitExceeded
    );
    for handle in handles.into_iter().rev() {
        registry
            .complete(&ServiceReleaseRequest { handle })
            .unwrap();
    }
    registry
        .complete_root(&ServiceRootCompleteRequest {
            frame: first.caller_frame,
        })
        .unwrap();
    assert_eq!(registry.counts(), (0, 0, 0));
}

#[test]
fn sibling_concurrency_is_bounded_per_root_without_cross_root_interference() {
    let fixture = fixture();
    let registry = ServiceInvocationRegistry::new(fixture.storage, VersionPins::new());
    let first = registry
        .resolve(&resolve_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
            None,
        ))
        .unwrap();
    let mut handles = vec![first.handle.clone()];
    for _ in 1..MAX_CONCURRENT_CALLS {
        handles.push(
            registry
                .resolve(&resolve_request(
                    fixture.target_version,
                    "SELF",
                    fixture.target_digest,
                    Some(first.frame.clone()),
                ))
                .unwrap()
                .handle,
        );
    }
    assert_eq!(
        registry
            .resolve(&resolve_request(
                fixture.target_version,
                "SELF",
                fixture.target_digest,
                Some(first.frame),
            ))
            .unwrap_err()
            .code(),
        ErrorCode::ServiceLimitExceeded
    );

    let independent = registry
        .resolve(&resolve_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
            None,
        ))
        .unwrap();
    registry
        .complete(&ServiceReleaseRequest {
            handle: independent.handle,
        })
        .unwrap();
    registry
        .complete_root(&ServiceRootCompleteRequest {
            frame: independent.caller_frame,
        })
        .unwrap();

    for handle in handles.into_iter().rev() {
        registry
            .complete(&ServiceReleaseRequest { handle })
            .unwrap();
    }
    registry
        .complete_root(&ServiceRootCompleteRequest {
            frame: first.caller_frame,
        })
        .unwrap();
    assert_eq!(registry.counts(), (0, 0, 0));
}

#[test]
fn sequential_calls_share_one_total_budget_even_after_each_operation_drains() {
    let fixture = fixture();
    let registry = ServiceInvocationRegistry::new(fixture.storage, VersionPins::new());
    let first = registry
        .resolve(&resolve_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
            None,
        ))
        .unwrap();
    registry
        .complete(&ServiceReleaseRequest {
            handle: first.handle.clone(),
        })
        .unwrap();
    for _ in 1..MAX_TOTAL_CALLS {
        let admission = registry
            .resolve(&resolve_request(
                fixture.caller_version,
                "TARGET",
                fixture.caller_digest,
                Some(first.caller_frame.clone()),
            ))
            .unwrap();
        registry
            .complete(&ServiceReleaseRequest {
                handle: admission.handle,
            })
            .unwrap();
    }
    assert_eq!(
        registry
            .resolve(&resolve_request(
                fixture.caller_version,
                "TARGET",
                fixture.caller_digest,
                Some(first.caller_frame.clone()),
            ))
            .unwrap_err()
            .code(),
        ErrorCode::ServiceLimitExceeded
    );
    registry
        .complete_root(&ServiceRootCompleteRequest {
            frame: first.caller_frame,
        })
        .unwrap();
    assert_eq!(registry.counts(), (0, 0, 0));
}

#[test]
fn confirmed_generation_exit_invalidates_handles_and_releases_every_pin() {
    let fixture = fixture();
    let pins = VersionPins::new();
    let registry = ServiceInvocationRegistry::new(fixture.storage, pins.clone());

    let admission = registry
        .resolve(&resolve_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
            None,
        ))
        .unwrap();
    let retention = registry
        .retain(&ServiceRetainRequest {
            handle: admission.handle.clone(),
            owner: RetentionOwner::Target,
        })
        .unwrap();
    assert_eq!(registry.counts(), (1, 1, 1));

    registry.clear_after_child_exit(open_compute_core::StartupId::generate());

    assert_eq!(registry.counts(), (0, 0, 0));
    assert_eq!(pins.count(fixture.caller_version), 0);
    assert_eq!(pins.count(fixture.target_version), 0);
    assert_eq!(
        registry
            .begin_capability(&CapabilityBeginRequest {
                retention,
                parent_frame: None,
            })
            .unwrap_err()
            .code(),
        ErrorCode::ServiceBindingDenied
    );

    let current = registry
        .resolve(&resolve_request(
            fixture.caller_version,
            "TARGET",
            fixture.caller_digest,
            None,
        ))
        .unwrap();
    registry.clear_after_child_exit(open_compute_core::StartupId::generate());
    assert_eq!(registry.counts(), (0, 0, 0));
    assert_eq!(pins.count(fixture.caller_version), 0);
    assert_eq!(pins.count(fixture.target_version), 0);
    registry.clear_after_child_exit(open_compute_core::StartupId::generate());
    assert_eq!(registry.counts(), (0, 0, 0));
    assert_eq!(
        registry
            .complete(&ServiceReleaseRequest {
                handle: current.handle,
            })
            .unwrap(),
        ()
    );
}

#[test]
fn complete_dispatch_validates_request_id_and_is_idempotent() {
    let fixture = fixture();
    let registry = ServiceInvocationRegistry::new(fixture.storage, VersionPins::new());
    assert_eq!(
        registry
            .complete_dispatch(&ServiceDispatchCompleteRequest {
                request_id: "not-a-uuid".to_owned(),
            })
            .unwrap_err()
            .code(),
        ErrorCode::ServiceBindingDenied
    );
    let request_id = Uuid::now_v7().to_string();
    registry
        .complete_dispatch(&ServiceDispatchCompleteRequest {
            request_id: request_id.clone(),
        })
        .unwrap();
    registry
        .complete_dispatch(&ServiceDispatchCompleteRequest { request_id })
        .unwrap();
}
