//! P28.5 tests: durable qualification probe journaling, startup recovery before `qualify()`,
//! unknown-create disconnect recovery, fail-closed refusal on non-matching containers,
//! and strict independence from execution-lease fencing.

use super::*;
use crate::container_broker::{
    engine::Engine,
    journal::{
        Journal, PROBE_LABEL_BROKER, PROBE_LABEL_ID, PROBE_LABEL_ROLE, ProbeJournalEntry,
        QualificationProbeRole, RESOURCE_PROBE_RESOURCES,
    },
    server::recovery::reconcile_qualification_probes,
};

fn synthetic_resource_probe_container(entry: &ProbeJournalEntry, helper_volume: &str) -> Value {
    let id = hex::encode(Sha256::digest(format!("resource:{}", entry.probe_id)));
    let mounts = crate::container_broker::helper::mount(helper_volume);
    let host = json!({
        "NetworkMode": "none",
        "NanoCpus": RESOURCE_PROBE_RESOURCES.cpu_nanos,
        "Memory": RESOURCE_PROBE_RESOURCES.memory_bytes,
        "MemorySwap": RESOURCE_PROBE_RESOURCES.memory_bytes,
        "PidsLimit": RESOURCE_PROBE_RESOURCES.pids,
        "Ulimits": [{"Name": "nofile", "Soft": RESOURCE_PROBE_RESOURCES.open_files, "Hard": RESOURCE_PROBE_RESOURCES.open_files}],
        "Tmpfs": run_tmpfs(RESOURCE_PROBE_RESOURCES.memory_bytes),
        "StorageOpt": {"size": RESOURCE_PROBE_RESOURCES.disk_bytes.to_string()},
        "LogConfig": {"Type": "none", "Config": {}},
        "SecurityOpt": ["no-new-privileges:true"],
        "Mounts": mounts,
    });
    json!({
        "Id": id,
        "Name": format!("/{}", entry.container_name),
        "Image": entry.image,
        "Config": {
            "Labels": {
                PROBE_LABEL_ID: entry.probe_id,
                PROBE_LABEL_ROLE: QualificationProbeRole::Resource.as_str(),
                PROBE_LABEL_BROKER: entry.broker_id,
            }
        },
        "HostConfig": host,
        "Mounts": helper_input::mounts_from_request(&host),
        "State": {"Running": false, "Paused": false, "Status": "created", "ExitCode": 0, "Pid": 0, "StartedAt": "2026-10-10T00:00:00Z"}
    })
}

fn synthetic_sidecar_probe_container(entry: &ProbeJournalEntry) -> Value {
    let lease_key = entry.container_name.strip_suffix("-proxy").unwrap();
    let id = hex::encode(Sha256::digest(format!("sidecar:{}", entry.probe_id)));
    let host = json!({
        "NetworkMode": "bridge",
        "PublishAllPorts": true,
        "CapAdd": ["NET_ADMIN"],
        "NanoCpus": entry.resources.cpu_nanos,
        "Memory": entry.resources.memory_bytes,
        "MemorySwap": entry.resources.memory_bytes,
        "PidsLimit": entry.resources.pids,
        "Ulimits": [{"Name": "nofile", "Soft": entry.resources.open_files, "Hard": entry.resources.open_files}],
        "StorageOpt": {"size": entry.resources.disk_bytes.to_string()},
        "LogConfig": {"Type": "none", "Config": {}},
    });
    json!({
        "Id": id,
        "Name": format!("/{}", entry.container_name),
        "Image": entry.image,
        "Config": {
            "Labels": {
                "dev.open-compute.container.lease": lease_key,
                "dev.open-compute.container.owner": lease_key,
                "dev.open-compute.container.start": lease_key,
                "dev.open-compute.container.contract": lease_key,
                "dev.open-compute.container.manifest": lease_key,
                "dev.open-compute.container.role": "proxy",
                PROBE_LABEL_ID: entry.probe_id,
                PROBE_LABEL_ROLE: QualificationProbeRole::Sidecar.as_str(),
                PROBE_LABEL_BROKER: entry.broker_id,
            }
        },
        "HostConfig": host,
        "Mounts": [],
        "State": {"Running": false, "Paused": false, "Status": "created", "ExitCode": 0, "Pid": 0, "StartedAt": "2026-10-10T00:00:00Z"}
    })
}

#[tokio::test]
async fn qualification_probe_journal_is_persisted_pre_create_with_trusted_labels_and_cleared_on_success()
 {
    let mut broker = RestartBroker::new().await;
    *broker.state.probe_create_dir.lock().await = Some(broker.config.state_dir.clone());
    let _provider = broker.start().await;

    let observed = broker
        .state
        .probe_journal_present_on_create
        .lock()
        .await
        .clone();
    assert_eq!(observed.len(), 2);
    assert!(observed[0].0.starts_with("oc-qualification-"));
    assert!(
        observed[0].1,
        "resource probe journal must exist on disk before /containers/create"
    );
    assert!(observed[1].0.ends_with("-proxy"));
    assert!(
        observed[1].1,
        "sidecar probe journal must exist on disk before /containers/create"
    );

    // Both probe journal files are removed after verified 404 cleanup.
    let remaining_probe_files: Vec<_> = std::fs::read_dir(&broker.config.state_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("probe-pending-")
        })
        .collect();
    assert!(remaining_probe_files.is_empty());
    assert!(broker.state.containers.lock().await.is_empty());
    broker.retire().await;
}

#[tokio::test]
async fn broker_startup_reconciles_crashed_resource_and_sidecar_probes_independently_of_lease_fences()
 {
    let mut broker = RestartBroker::new().await;
    let lease_fence_key = "7".repeat(64);
    let resource_name = format!("oc-qualification-{}", uuid::Uuid::new_v4());
    let sidecar_key = "6".repeat(64);
    let sidecar_name = format!("{sidecar_key}-proxy");

    // Simulate a prior Broker crash leaving:
    // 1) an execution-lease fence (`pending-<lease_fence_key>`),
    // 2) an orphaned resource probe + its durable `probe-pending-*` file,
    // 3) an orphaned sidecar probe + its durable `probe-pending-*` file.
    let (resource_id, sidecar_id) = {
        let journal = Journal::open(&broker.config.state_dir, broker.config.max_leases).unwrap();
        journal.begin(&lease_fence_key).unwrap();

        let resource_entry = ProbeJournalEntry {
            version: 1,
            probe_id: "1".repeat(64),
            broker_id: journal.broker_id().to_owned(),
            role: QualificationProbeRole::Resource,
            container_name: resource_name.clone(),
            image: broker.config.qualification_image.clone(),
            resources: RESOURCE_PROBE_RESOURCES,
            helper_volume: Some(broker.config.exec_helper_volume.clone()),
        };
        let sidecar_entry = ProbeJournalEntry {
            version: 1,
            probe_id: "2".repeat(64),
            broker_id: journal.broker_id().to_owned(),
            role: QualificationProbeRole::Sidecar,
            container_name: sidecar_name.clone(),
            image: broker.config.sidecar_image.clone().unwrap(),
            resources: broker.config.resources,
            helper_volume: None,
        };
        journal.begin_probe(&resource_entry).unwrap();
        journal.begin_probe(&sidecar_entry).unwrap();

        // Execution-lease keys must remain completely independent of probe journals.
        assert_eq!(journal.keys().unwrap().len(), 1);
        assert!(journal.contains(&lease_fence_key).unwrap());
        assert!(!journal.contains(&resource_entry.probe_id).unwrap());

        let resource_container =
            synthetic_resource_probe_container(&resource_entry, &broker.config.exec_helper_volume);
        let sidecar_container = synthetic_sidecar_probe_container(&sidecar_entry);
        let resource_id = resource_container["Id"].as_str().unwrap().to_owned();
        let sidecar_id = sidecar_container["Id"].as_str().unwrap().to_owned();
        let mut containers = broker.state.containers.lock().await;
        containers.insert(resource_name.clone(), resource_container);
        containers.insert(sidecar_name.clone(), sidecar_container);
        (resource_id, sidecar_id)
    };

    // Starting the Broker must reconcile both orphan probes BEFORE qualify(), verify 404,
    // clear both probe journal files, and leave the execution-lease fence intact.
    let _provider = broker.start().await;
    assert!(broker.state.containers.lock().await.is_empty());

    let requests = broker.state.requests.lock().await.clone();
    let first_info = requests
        .iter()
        .position(|req| req == "GET /info")
        .expect("qualify must run after probe reconciliation");
    let resource_delete = requests
        .iter()
        .position(|req| req == &format!("DELETE /containers/{resource_id}"))
        .expect("orphan resource probe must be deleted by attested Docker ID");
    let sidecar_delete = requests
        .iter()
        .position(|req| req == &format!("DELETE /containers/{sidecar_id}"))
        .expect("orphan sidecar probe must be deleted by attested Docker ID");
    assert!(
        resource_delete < first_info && sidecar_delete < first_info,
        "orphan qualification probes must be reconciled before qualify() runs"
    );

    // Execution-lease fence stays intact in /open-compute/v1/inventory and on disk.
    let inventory: Vec<String> = serde_json::from_slice(
        &broker
            .client()
            .get("http://localhost/open-compute/v1/inventory")
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(inventory, vec![lease_fence_key.clone()]);
    assert!(
        broker
            .config
            .state_dir
            .join(format!("pending-{lease_fence_key}"))
            .is_file()
    );
    assert!(
        !broker
            .config
            .state_dir
            .join(format!("probe-pending-{}", "1".repeat(64)))
            .exists()
    );
    assert!(
        !broker
            .config
            .state_dir
            .join(format!("probe-pending-{}", "2".repeat(64)))
            .exists()
    );

    broker.retire().await;
}

#[tokio::test]
async fn unknown_create_disconnect_reconciles_orphaned_resource_and_sidecar_probes_immediately() {
    use http_body_util::BodyExt as _;

    for target_role in ["resource", "sidecar"] {
        let broker = RestartBroker::new().await;
        let proxy_path = broker
            .config
            .state_dir
            .parent()
            .unwrap()
            .join(format!("disconnect-{target_role}.sock"));
        let listener = tokio::net::UnixListener::bind(&proxy_path).unwrap();
        let backend_client = reqwest::Client::builder()
            .unix_socket(broker.config.engine_socket.clone())
            .no_proxy()
            .build()
            .unwrap();
        let drop_once = Arc::new(AtomicBool::new(true));
        let target = target_role.to_owned();
        let proxy_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let backend = backend_client.clone();
                let drop_once = Arc::clone(&drop_once);
                let target = target.clone();
                tokio::spawn(async move {
                    let io = hyper_util::rt::TokioIo::new(stream);
                    let service = hyper::service::service_fn(
                        move |req: hyper::Request<hyper::body::Incoming>| {
                            let backend = backend.clone();
                            let drop_once = Arc::clone(&drop_once);
                            let target = target.clone();
                            async move {
                                let method = req.method().clone();
                                let pq = req
                                    .uri()
                                    .path_and_query()
                                    .map_or("/", |v| v.as_str())
                                    .to_owned();
                                let is_target_create = method == Method::POST
                                    && pq.starts_with("/containers/create?name=")
                                    && ((target == "resource" && pq.contains("oc-qualification-"))
                                        || (target == "sidecar" && pq.contains("-proxy")));
                                let content_type = req
                                    .headers()
                                    .get("content-type")
                                    .and_then(|v| v.to_str().ok())
                                    .map(ToOwned::to_owned);
                                let body_bytes = req
                                    .into_body()
                                    .collect()
                                    .await
                                    .map_err(std::io::Error::other)?
                                    .to_bytes();
                                let mut forward = backend
                                    .request(method, format!("http://localhost{pq}"))
                                    .body(body_bytes);
                                if let Some(ct) = content_type {
                                    forward = forward.header("Content-Type", ct);
                                }
                                let upstream =
                                    forward.send().await.map_err(std::io::Error::other)?;
                                if is_target_create && drop_once.swap(false, Ordering::SeqCst) {
                                    assert_eq!(upstream.status().as_u16(), 201);
                                    return Err::<Response<Body>, std::io::Error>(
                                        std::io::Error::other("simulated mid-create disconnect"),
                                    );
                                }
                                let status = upstream.status();
                                let bytes =
                                    upstream.bytes().await.map_err(std::io::Error::other)?;
                                Ok(Response::builder()
                                    .status(status)
                                    .body(Body::from(bytes))
                                    .unwrap())
                            }
                        },
                    );
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(io, service)
                        .await;
                });
            }
        });

        let mut cfg = broker.config.clone();
        cfg.engine_socket = proxy_path;
        let engine = Engine::new(&cfg.engine_socket, "/_ping").await.unwrap();
        let journal = Journal::open(&cfg.state_dir, cfg.max_leases).unwrap();

        let result = engine.qualify(&cfg, &journal).await;
        assert!(
            result.is_err(),
            "ambiguous/disconnected {target_role} probe create must fail qualification"
        );
        // Immediate reconciliation must have deleted the container Docker created and cleared the journal!
        assert!(
            broker.state.containers.lock().await.is_empty(),
            "orphan {target_role} probe created before disconnect must be cleaned up immediately"
        );
        assert!(
            journal.probe_entries().unwrap().is_empty(),
            "probe journal must be cleared after verified 404 cleanup"
        );
        let requests = broker.state.requests.lock().await;
        assert!(
            requests
                .iter()
                .any(|r| r.starts_with("DELETE /containers/"))
        );
        proxy_task.abort();
    }
}

#[tokio::test]
async fn qualification_probe_recovery_refuses_to_delete_non_matching_or_unlabeled_containers() {
    let broker = RestartBroker::new().await;
    let engine = Engine::new(&broker.config.engine_socket, "/_ping")
        .await
        .unwrap();
    let journal = Journal::open(&broker.config.state_dir, broker.config.max_leases).unwrap();

    let resource_name = format!("oc-qualification-{}", uuid::Uuid::new_v4());
    let entry = ProbeJournalEntry {
        version: 1,
        probe_id: "3".repeat(64),
        broker_id: journal.broker_id().to_owned(),
        role: QualificationProbeRole::Resource,
        container_name: resource_name.clone(),
        image: broker.config.qualification_image.clone(),
        resources: RESOURCE_PROBE_RESOURCES,
        helper_volume: Some(broker.config.exec_helper_volume.clone()),
    };
    journal.begin_probe(&entry).unwrap();

    let valid = synthetic_resource_probe_container(&entry, &broker.config.exec_helper_volume);
    let mut unlabeled = valid.clone();
    unlabeled["Config"]["Labels"] = json!({});

    let mut wrong_broker = valid.clone();
    wrong_broker["Config"]["Labels"][PROBE_LABEL_BROKER] = json!("9".repeat(64));

    let mut wrong_probe_id = valid.clone();
    wrong_probe_id["Config"]["Labels"][PROBE_LABEL_ID] = json!("8".repeat(64));

    let mut wrong_image = valid.clone();
    wrong_image["Image"] = json!(format!("sha256:{}", "0".repeat(64)));

    let mut wrong_host_config = valid.clone();
    wrong_host_config["HostConfig"]["Privileged"] = json!(true);

    let mut wrong_network = valid.clone();
    wrong_network["HostConfig"]["NetworkMode"] = json!("bridge");

    for (label, tampered) in [
        ("unlabeled", unlabeled),
        ("wrong_broker", wrong_broker),
        ("wrong_probe_id", wrong_probe_id),
        ("wrong_image", wrong_image),
        ("wrong_host_config", wrong_host_config),
        ("wrong_network", wrong_network),
    ] {
        broker.state.requests.lock().await.clear();
        broker
            .state
            .containers
            .lock()
            .await
            .insert(resource_name.clone(), tampered);

        assert!(
            reconcile_qualification_probes(&engine, &journal)
                .await
                .is_err(),
            "must refuse to delete {label} container"
        );
        assert!(
            broker
                .state
                .containers
                .lock()
                .await
                .contains_key(&resource_name),
            "{label} container must remain untouched"
        );
        assert!(
            !broker
                .state
                .requests
                .lock()
                .await
                .iter()
                .any(|req| req.starts_with("DELETE ")),
            "must never issue DELETE for {label} container"
        );
        assert_eq!(journal.probe_entries().unwrap().len(), 1);
    }

    // Once the container genuinely matches the journal proof, reconciliation succeeds cleanly.
    broker
        .state
        .containers
        .lock()
        .await
        .insert(resource_name.clone(), valid);
    reconcile_qualification_probes(&engine, &journal)
        .await
        .unwrap();
    assert!(broker.state.containers.lock().await.is_empty());
    assert!(journal.probe_entries().unwrap().is_empty());
}

#[tokio::test]
async fn reconcile_deletes_by_attested_id_and_retains_recent_404_during_grace() {
    let broker = RestartBroker::new().await;
    let engine = Engine::new(&broker.config.engine_socket, "/_ping")
        .await
        .unwrap();
    let journal = Journal::open(&broker.config.state_dir, broker.config.max_leases).unwrap();
    let probe_id = "c".repeat(64);
    let container_name = format!("oc-qualification-{}", uuid::Uuid::new_v4());
    let entry = ProbeJournalEntry {
        version: 1,
        probe_id: probe_id.clone(),
        broker_id: journal.broker_id().to_owned(),
        role: QualificationProbeRole::Resource,
        container_name: container_name.clone(),
        image: broker.config.qualification_image.clone(),
        resources: RESOURCE_PROBE_RESOURCES,
        helper_volume: Some(broker.config.exec_helper_volume.clone()),
    };
    journal.begin_probe(&entry).unwrap();

    // Immediate 404 keeps the journal intent alive during the unknown-create grace window.
    reconcile_qualification_probes(&engine, &journal)
        .await
        .unwrap();
    assert_eq!(journal.probe_entries().unwrap().len(), 1);

    // When the container becomes visible, DELETE targets its attested Docker ID, not its mutable name.
    let valid = synthetic_resource_probe_container(&entry, &broker.config.exec_helper_volume);
    let expected_id = valid["Id"].as_str().unwrap().to_owned();
    broker
        .state
        .containers
        .lock()
        .await
        .insert(container_name.clone(), valid);
    broker.state.requests.lock().await.clear();
    reconcile_qualification_probes(&engine, &journal)
        .await
        .unwrap();
    let requests = broker.state.requests.lock().await.clone();
    assert!(
        requests
            .iter()
            .any(|req| req == &format!("DELETE /containers/{expected_id}")),
        "expected DELETE by immutable Docker ID, got {requests:?}"
    );
    assert!(journal.probe_entries().unwrap().is_empty());
}

#[tokio::test]
async fn journal_open_cleans_stale_atomic_temp_file_and_rejects_unrelated_files() {
    let broker = RestartBroker::new().await;
    let state_dir = &broker.config.state_dir;
    let temp_name = format!(".tmp-{}", uuid::Uuid::now_v7().as_hyphenated());
    let temp_path = state_dir.join(&temp_name);
    std::fs::write(&temp_path, b"partial").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let _journal = Journal::open(state_dir, broker.config.max_leases).unwrap();
    assert!(!temp_path.exists());
    drop(_journal);

    let junk = state_dir.join(".tmp-not-a-uuid");
    std::fs::write(&junk, b"junk").unwrap();
    assert!(Journal::open(state_dir, broker.config.max_leases).is_err());
}
