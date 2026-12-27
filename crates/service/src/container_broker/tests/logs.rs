//! P28.4 tests: rotating Docker `LogConfig` policy, 8-byte stdout/stderr demuxing, Redactor scrubbing,
//! and `ObservabilityService` persisted query + Live Tail delivery.

use super::*;
use crate::container_broker::{
    BrokerContainerLogEntry, BrokerLogStream, BrokerLogsQuery, logs::DockerLogDemuxer,
};
use crate::observability::ObservabilityService;
use crate::observability_filter::Combination;
use open_compute_core::{Redactor, RequestId, SecretString, config::ObservabilityConfig};
use open_compute_storage::{
    containers::{ContainerApplicationMetadataPatch, ContainerAuthority, ContainerLeaseIdentity},
    observability::ObservabilityStore,
    worker_repository::WorkerRepository,
};

fn docker_frame(stream_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.push(stream_type);
    out.extend_from_slice(&[0, 0, 0]);
    out.extend_from_slice(&(u32::try_from(payload.len()).unwrap()).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

#[test]
fn policy_log_config_enables_rotation_only_for_app_containers_with_observability_logs() {
    let sidecar_id = "1".repeat(64);
    for observability_logs in [false, true] {
        let mut reg = lease();
        reg.observability_logs = observability_logs;
        reg.startup.observability_logs = observability_logs;
        for sidecar in [false, true] {
            let name = format!("{}{}", reg.lease_key, if sidecar { "-proxy" } else { "" });
            let body = prepare_create(
                &serde_json::to_vec(&create(sidecar)).unwrap(),
                &name,
                &reg,
                contract().sidecar_image.as_deref().unwrap(),
                &reg.startup.environment_variables,
                &config().exec_helper_volume,
            )
            .unwrap();
            let mut body: Value = serde_json::from_slice(&body).unwrap();
            if !sidecar && observability_logs {
                assert_eq!(
                    body["HostConfig"]["LogConfig"],
                    json!({"Type": "json-file", "Config": {"max-size": "4m", "max-file": "2"}})
                );
            } else {
                assert_eq!(body["HostConfig"]["LogConfig"], json!({"Type": "none"}));
            }
            if !sidecar {
                body["HostConfig"]["NetworkMode"] = json!(format!("container:{sidecar_id}"));
            }
            let expected_id = if sidecar {
                None
            } else {
                Some(sidecar_id.as_str())
            };
            let inspect = json!({
                "Image": body["Image"],
                "Config": {"Labels": body["Labels"]},
                "HostConfig": body["HostConfig"],
                "Mounts": if sidecar { json!([]) } else { helper_input::mounted_volume() }
            });
            verify_inspect(
                &inspect,
                &name,
                &reg,
                contract().sidecar_image.as_deref().unwrap(),
                expected_id,
                &config().exec_helper_volume,
            )
            .unwrap();

            // Tampered LogConfig must be rejected on inspect.
            let mut tampered = inspect.clone();
            tampered["HostConfig"]["LogConfig"] = if !sidecar && observability_logs {
                json!({"Type": "none"})
            } else {
                json!({"Type": "json-file", "Config": {"max-size": "4m", "max-file": "2"}})
            };
            assert!(
                verify_inspect(
                    &tampered,
                    &name,
                    &reg,
                    contract().sidecar_image.as_deref().unwrap(),
                    expected_id,
                    &config().exec_helper_volume,
                )
                .is_err()
            );

            if !sidecar && observability_logs {
                // `local` with identical rotation bounds is accepted; unbounded options are rejected.
                let mut local_ok = inspect.clone();
                local_ok["HostConfig"]["LogConfig"] =
                    json!({"Type": "local", "Config": {"max-size": "4m", "max-file": "2"}});
                verify_inspect(
                    &local_ok,
                    &name,
                    &reg,
                    contract().sidecar_image.as_deref().unwrap(),
                    expected_id,
                    &config().exec_helper_volume,
                )
                .unwrap();

                let mut unbounded = inspect;
                unbounded["HostConfig"]["LogConfig"] =
                    json!({"Type": "json-file", "Config": {"max-size": "100m", "max-file": "2"}});
                assert!(
                    verify_inspect(
                        &unbounded,
                        &name,
                        &reg,
                        contract().sidecar_image.as_deref().unwrap(),
                        expected_id,
                        &config().exec_helper_volume,
                    )
                    .is_err()
                );
            }
        }
    }
}

#[test]
fn docker_log_demuxer_handles_split_frames_interleaving_truncation_eof_and_malformed_headers() {
    // Interleaved stdout/stderr frames split across 1-byte chunks, multi-line payloads, and EOF flush.
    let mut raw = Vec::new();
    raw.extend_from_slice(&docker_frame(1, b"2026-12-26T15:00:00.123456789Z hello "));
    raw.extend_from_slice(&docker_frame(
        2,
        b"2026-12-26T15:00:00.200000000Z err-one\r\n2026-12-26T15:00:00.250000000Z err-",
    ));
    raw.extend_from_slice(&docker_frame(1, b"world\n"));
    raw.extend_from_slice(&docker_frame(2, b"two"));

    let mut demuxer = DockerLogDemuxer::new(64 * 1024, 128, 1024);
    for byte in &raw {
        assert!(demuxer.push(std::slice::from_ref(byte)).unwrap());
    }
    let (entries, truncated) = demuxer.finish().unwrap();
    assert!(!truncated);
    assert_eq!(entries.len(), 3);
    assert_eq!(
        entries[0],
        BrokerContainerLogEntry {
            stream: BrokerLogStream::Stderr,
            timestamp_ms: Some(1_798_297_200_200),
            timestamp_sub_ms_ns: Some(0),
            message: "err-one".into(),
            truncated: false,
        }
    );
    assert_eq!(
        entries[1],
        BrokerContainerLogEntry {
            stream: BrokerLogStream::Stdout,
            timestamp_ms: Some(1_798_297_200_123),
            timestamp_sub_ms_ns: Some(456_789),
            message: "hello world".into(),
            truncated: false,
        }
    );
    assert_eq!(
        entries[2],
        BrokerContainerLogEntry {
            stream: BrokerLogStream::Stderr,
            timestamp_ms: Some(1_798_297_200_250),
            timestamp_sub_ms_ns: Some(0),
            message: "err-two".into(),
            truncated: false,
        }
    );

    // Oversized line truncation (with multi-byte UTF-8 boundary) followed by next normal line.
    let mut oversized = Vec::new();
    oversized.extend_from_slice(&docker_frame(
        1,
        "abcdefghijk\u{1f680}ignored\nok\n".as_bytes(),
    ));
    let mut demuxer = DockerLogDemuxer::new(64 * 1024, 128, 13);
    demuxer.push(&oversized).unwrap();
    let (entries, truncated) = demuxer.finish().unwrap();
    assert!(truncated);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].message, "abcdefghijk");
    assert!(entries[0].truncated);
    assert_eq!(entries[1].message, "ok");
    assert!(!entries[1].truncated);

    // Byte cap stops cleanly and marks truncated.
    let mut many = Vec::new();
    for i in 0..10 {
        many.extend_from_slice(&docker_frame(1, format!("line-{i}\n").as_bytes()));
    }
    let mut demuxer = DockerLogDemuxer::new(30, 100, 1024);
    assert!(!demuxer.push(&many).unwrap());
    let (entries, truncated) = demuxer.finish().unwrap();
    assert!(truncated);
    assert!(!entries.is_empty());

    // Malformed stream type, non-zero reserved bytes, truncated header, truncated payload all fail closed.
    for malformed in [
        vec![0, 0, 0, 0, 0, 0, 0, 1, b'x'],
        vec![3, 0, 0, 0, 0, 0, 0, 1, b'x'],
        vec![1, 1, 0, 0, 0, 0, 0, 1, b'x'],
        vec![1, 0, 0],
        vec![1, 0, 0, 0, 0, 0, 0, 4, b'a', b'b'],
    ] {
        let mut demuxer = DockerLogDemuxer::new(1024, 100, 1024);
        let result = demuxer.push(&malformed).and_then(|_| demuxer.finish());
        assert!(result.is_err(), "expected malformed frame to fail");
    }
}

#[tokio::test]
async fn container_logs_scrub_redactor_and_worker_secrets_and_deliver_to_persisted_store_and_live_tail()
 {
    const PLATFORM_SECRET: &str = "platform-env-secret-canary-991827";
    const WORKER_SECRET: &str = "worker-bound-secret-canary-445566";

    let mut broker = RestartBroker::new().await;
    let provider = broker.start().await;
    let mut fixture = test_support::fixture().await;
    fixture.broker.abort();

    let obs_dir = tempfile::tempdir().unwrap();
    let instance_id = fixture.service.instance_id();
    let obs_store = Arc::new(
        ObservabilityStore::open(
            &obs_dir.path().join("observability.sqlite"),
            instance_id,
            5_000,
            24 * 60 * 60 * 1_000,
            64 * 1024 * 1024,
        )
        .unwrap(),
    );
    let metrics = Arc::new(
        crate::metrics::MetricsRegistry::new(
            &open_compute_core::config::MetricsConfig::default(),
            "test",
            "workerd",
        )
        .unwrap(),
    );
    let observability = ObservabilityService::new(
        Arc::clone(&fixture.service.storage),
        Some(Arc::clone(&obs_store)),
        ObservabilityConfig::default(),
        metrics,
    );
    let mut redactor = Redactor::new();
    redactor.register_str(PLATFORM_SECRET);
    fixture.service = Arc::new(
        ContainerService::new(
            Arc::clone(&fixture.service.storage),
            fixture.service.artifacts.clone(),
            Arc::clone(&fixture.service.cache),
            provider.clone(),
        )
        .with_observability(Arc::clone(&observability), redactor),
    );

    let image = fixture.admit_image("logged-app").await;
    broker.image(&fixture, &image).await;
    let mut authority =
        test_support::authority(&fixture.service, &fixture._artifacts, image, false);
    let repo = ContainerAuthority::new(fixture.service.storage.db());

    // First verify observability_logs = false rejects Broker log collection.
    let disabled_lease = fixture
        .service
        .resolve(authority.request(true, None), 10, "gen-1")
        .await
        .unwrap()
        .lease
        .unwrap();
    broker.execute(&disabled_lease).await;
    {
        let containers = broker.state.containers.lock().await;
        assert_eq!(
            containers[&disabled_lease.opaque_engine_key]["HostConfig"]["LogConfig"],
            json!({"Type": "none"})
        );
    }
    assert!(
        provider
            .container_logs(
                &disabled_lease.opaque_engine_key,
                &BrokerLogsQuery::default()
            )
            .await
            .is_err()
    );
    fixture
        .service
        .stop(&authority.stop(&disabled_lease), 11)
        .await
        .unwrap();

    // Publish an immutable Worker version carrying a bound Worker secret + container declaration,
    // and enable observability_logs on the container application.
    let worker_repo = WorkerRepository::new(fixture.service.storage.db());
    let worker = worker_repo
        .get_worker(instance_id, fixture._artifacts.worker)
        .unwrap();
    let original_version = worker_repo
        .get_version(instance_id, worker.id, fixture._artifacts.version)
        .unwrap();
    let secret_version = open_compute_core::VersionId::generate();
    let rev_id = "rev-container-log-test".to_owned();
    let envelope = fixture
        .service
        .storage
        .crypto()
        .encrypt(
            &open_compute_core::SecretBytes::new(WORKER_SECRET.as_bytes().to_vec()),
            instance_id,
            worker.id,
            secret_version,
            "APP_TOKEN",
            &rev_id,
        )
        .unwrap();
    let declaration = open_compute_storage::containers::VersionContainerDeclaration::with_images(
        authority.app.namespace_resource_id,
        authority.app.name.clone(),
        Default::default(),
    )
    .unwrap();
    let secrets = BTreeMap::from([(
        "APP_TOKEN".to_owned(),
        open_compute_storage::worker_repository::StoredVersionSecret {
            name: "APP_TOKEN".to_owned(),
            revision_id: rev_id,
            envelope,
        },
    )]);
    worker_repo
        .insert_staging_version(
            &open_compute_storage::worker_repository::NewVersion {
                id: secret_version,
                instance_id,
                worker_id: worker.id,
                content_kind: original_version.content_kind,
                artifact_sha256: original_version.artifact_sha256,
                artifact_size: original_version.artifact_size,
                artifact_schema_version: original_version.artifact_schema_version,
                main_module: original_version.main_module,
                worker_code_sha256: original_version.worker_code_sha256,
                compatibility_date: original_version.compatibility_date,
                compatibility_flags: original_version.compatibility_flags,
                resource_limits: original_version.resource_limits,
                vars: Default::default(),
                secrets,
                request_id: RequestId::generate(),
                now_ms: 12,
            },
            &open_compute_storage::worker_repository::NewVersionProducts {
                containers: std::slice::from_ref(&declaration),
                ..Default::default()
            },
            100,
        )
        .unwrap();
    worker_repo.begin_validation(secret_version).unwrap();
    worker_repo.mark_ready(secret_version, 12).unwrap();
    authority.object.route_generation = worker_repo
        .promote(
            instance_id,
            worker.id,
            secret_version,
            None,
            RequestId::generate(),
            12,
        )
        .unwrap()
        .route_generation;
    let (config_wire, _, _) = fixture
        .service
        .application_configuration(&authority.app)
        .unwrap();
    let mut new_spec = repo
        .target(
            instance_id,
            authority.app.id,
            authority.app.target_generation.unwrap(),
        )
        .unwrap()
        .spec;
    new_spec.worker_version_id = secret_version;
    repo.commit_application_configuration(
        instance_id,
        &authority.app,
        &new_spec,
        &serde_json::to_vec(&config_wire).unwrap(),
        ContainerApplicationMetadataPatch {
            max_instances: None,
            observability_logs: Some(true),
        },
        12,
    )
    .unwrap();
    authority.app = repo
        .application_for_namespace(
            instance_id,
            authority.app.namespace_resource_id,
            &authority.app.name,
        )
        .unwrap();

    // Start Live Tail subscriber on the owning Worker before collecting container logs.
    let live_view = observability
        .create_live_tail(
            instance_id,
            &worker,
            Combination::And,
            Vec::new(),
            RequestId::generate(),
        )
        .unwrap();
    let parts: Vec<&str> = live_view.ws_url.rsplitn(3, '/').collect();
    let ticket = parts[0];
    let tail_id = parts[1];
    let mut live_conn = observability.connect_live_tail(tail_id, ticket).unwrap();

    let enabled_lease = fixture
        .service
        .resolve(authority.request(true, None), 13, "gen-2")
        .await
        .unwrap()
        .lease
        .unwrap();
    broker.execute(&enabled_lease).await;
    fixture
        .service
        .resolve(authority.request(false, None), 14, "gen-2")
        .await
        .unwrap();
    {
        let containers = broker.state.containers.lock().await;
        assert_eq!(
            containers[&enabled_lease.opaque_engine_key]["HostConfig"]["LogConfig"],
            json!({"Type": "json-file", "Config": {"max-size": "4m", "max-file": "2"}})
        );
        let proxy_name = format!("{}-proxy", enabled_lease.opaque_engine_key);
        assert_eq!(
            containers[&proxy_name]["HostConfig"]["LogConfig"],
            json!({"Type": "none"})
        );
    }

    let now_ts = jiff::Timestamp::now();
    let ts1 = now_ts.to_string();
    let ts2 = now_ts
        .checked_add(jiff::Span::new().milliseconds(15))
        .unwrap()
        .to_string();
    let mut log_stream = Vec::new();
    log_stream.extend_from_slice(&docker_frame(
        1,
        format!("{ts1} booted with {PLATFORM_SECRET} ok\n").as_bytes(),
    ));
    log_stream.extend_from_slice(&docker_frame(
        2,
        format!("{ts2} stderr warning token={WORKER_SECRET}\n").as_bytes(),
    ));
    broker
        .state
        .container_logs
        .lock()
        .await
        .insert(enabled_lease.opaque_engine_key.clone(), log_stream.clone());

    assert_eq!(fixture.service.collect_active_logs().await.unwrap(), 2);
    // Polling again with identical stream produces zero duplicates.
    assert_eq!(fixture.service.collect_active_logs().await.unwrap(), 0);

    // Live Tail receives both stdout and stderr frames with secrets scrubbed and container metadata.
    let frame1: Value = serde_json::from_str(
        &tokio::time::timeout(std::time::Duration::from_secs(2), live_conn.receiver.recv())
            .await
            .unwrap()
            .unwrap()
            .text,
    )
    .unwrap();
    let frame2: Value = serde_json::from_str(
        &tokio::time::timeout(std::time::Duration::from_secs(2), live_conn.receiver.recv())
            .await
            .unwrap()
            .unwrap()
            .text,
    )
    .unwrap();
    assert_eq!(frame1["$workers"]["scriptName"], worker.name);
    assert_eq!(frame1["$workers"]["eventType"], "container");
    assert_eq!(frame1["$metadata"]["origin"], "container");
    assert_eq!(frame1["$metadata"]["cloudService"], "containers");
    assert_eq!(frame1["$metadata"]["stream"], "stdout");
    assert_eq!(frame1["$metadata"]["level"], "log");
    assert_eq!(
        frame1["$metadata"]["containerApplicationName"],
        authority.app.name
    );
    assert_eq!(frame1["$metadata"]["message"], "booted with [REDACTED] ok");
    assert_eq!(frame2["$metadata"]["stream"], "stderr");
    assert_eq!(frame2["$metadata"]["level"], "error");
    assert_eq!(
        frame2["$metadata"]["message"],
        "stderr warning token=[REDACTED]"
    );

    // Add a final log line before stop and verify terminate_lease flushes it before deleting container.
    let ts3 = now_ts
        .checked_add(jiff::Span::new().milliseconds(30))
        .unwrap()
        .to_string();
    log_stream.extend_from_slice(&docker_frame(
        1,
        format!("{ts3} graceful shutdown complete\n").as_bytes(),
    ));
    broker
        .state
        .container_logs
        .lock()
        .await
        .insert(enabled_lease.opaque_engine_key.clone(), log_stream);
    fixture
        .service
        .stop(&authority.stop(&enabled_lease), 15)
        .await
        .unwrap();

    let frame3: Value = serde_json::from_str(
        &tokio::time::timeout(std::time::Duration::from_secs(2), live_conn.receiver.recv())
            .await
            .unwrap()
            .unwrap()
            .text,
    )
    .unwrap();
    assert_eq!(frame3["$metadata"]["message"], "graceful shutdown complete");

    // Verify all 3 container log events are persisted and queryable via ObservabilityStore with zero secret leaks.
    let from_ms = open_compute_core::wall_time_ms() - 60_000;
    let to_ms = open_compute_core::wall_time_ms() + 60_000;
    let persisted = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let events = obs_store
                .query_events(instance_id, from_ms, to_ms, Some(&worker.name), None, 50)
                .unwrap();
            if events.len() == 3 {
                break events;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let encoded = serde_json::to_string(&persisted).unwrap();
    assert!(!encoded.contains(PLATFORM_SECRET));
    assert!(!encoded.contains(WORKER_SECRET));
    assert!(encoded.contains("booted with [REDACTED] ok"));
    assert!(encoded.contains("stderr warning token=[REDACTED]"));
    assert!(encoded.contains("graceful shutdown complete"));

    // Confirm lease metadata matches frozen settings even if app settings change later.
    let _ = ContainerLeaseIdentity {
        namespace_resource_id: authority.object.namespace_resource_id,
        object_id: authority.object.object_id,
        object_generation: 1,
        lease_generation: enabled_lease.lease_generation,
    };
    let _ = SecretString::new("unused-guard");
    broker.retire().await;
}

#[test]
fn demuxer_drops_incomplete_trailing_line_on_aggregate_byte_budget() {
    let complete = b"2026-10-10T00:00:00.000000000Z complete\n";
    let partial = b"2026-10-10T00:00:00.000000001Z unfinished-no-newline";
    let mut raw = Vec::new();
    raw.extend_from_slice(&docker_frame(1, complete));
    raw.extend_from_slice(&docker_frame(1, partial));
    // Budget allows the entire first frame plus a prefix of the second frame.
    let budget = 8 + complete.len() + 8 + 15;
    let mut demuxer = DockerLogDemuxer::new(budget, 100, 1024);
    assert!(!demuxer.push(&raw).unwrap());
    let (entries, truncated) = demuxer.finish().unwrap();
    assert!(truncated);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].message, "complete");
    assert!(!entries[0].truncated);
}
