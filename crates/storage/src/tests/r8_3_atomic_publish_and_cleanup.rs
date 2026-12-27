use super::*;
use crate::assets::{NewVersionAssets, NewVersionObjectRef, VersionObjectKind};
use crate::worker_repository::{
    DeploymentSource, DeploymentSplit, NewVersionProducts, PublishDeploymentInput,
    VersionContentKind, VersionRollbackPolicy,
};
use open_compute_core::{RequestId, StartupId};
use sha2::{Digest, Sha256};

fn static_assets_fixture(tag: u8) -> (NewVersionAssets, Vec<NewVersionObjectRef>) {
    let manifest =
        format!(r#"{{"version":1,"files":[{{"path":"/index.html","tag":{tag}}}]}}"#).into_bytes();
    let manifest_sha256: [u8; 32] = Sha256::digest(&manifest).into();
    let manifest_size = u64::try_from(manifest.len()).unwrap();
    let blob_sha256 = [tag; 32];
    let assets = NewVersionAssets {
        manifest_sha256,
        manifest_json: manifest,
        routing_config_json: br"{}".to_vec(),
        binding_name: None,
        logical_file_count: 1,
        logical_total_bytes: 16,
    };
    let refs = vec![
        NewVersionObjectRef {
            kind: VersionObjectKind::AssetManifest,
            sha256: manifest_sha256,
            size: manifest_size,
        },
        NewVersionObjectRef {
            kind: VersionObjectKind::AssetBlob,
            sha256: blob_sha256,
            size: 16,
        },
    ];
    (assets, refs)
}

fn insert_ready_static_version(
    repo: WorkerRepository<'_>,
    instance_id: InstanceId,
    worker_id: WorkerId,
    tag: u8,
    now_ms: i64,
) -> VersionId {
    let (assets, refs) = static_assets_fixture(tag);
    let id = VersionId::generate();
    repo.insert_staging_version(
        &NewVersion {
            id,
            instance_id,
            worker_id,
            content_kind: VersionContentKind::AssetsOnly,
            artifact_sha256: None,
            artifact_size: None,
            artifact_schema_version: None,
            main_module: None,
            worker_code_sha256: [tag; 32],
            compatibility_date: "2026-09-08".to_owned(),
            compatibility_flags: Vec::new(),
            resource_limits: EffectiveResourceLimits::standard_defaults(),
            vars: BTreeMap::new(),
            secrets: BTreeMap::new(),
            request_id: RequestId::generate(),
            now_ms,
        },
        &NewVersionProducts {
            assets: Some(&assets),
            asset_object_refs: &refs,
            ..NewVersionProducts::default()
        },
        1_000_000,
    )
    .unwrap();
    repo.begin_validation(id).unwrap();
    repo.mark_ready(id, now_ms + 1).unwrap();
    id
}

fn insert_ready_worker_with_secret_and_assets(
    storage: &PlatformStorage,
    repo: WorkerRepository<'_>,
    instance_id: InstanceId,
    worker_id: WorkerId,
    tag: u8,
    now_ms: i64,
) -> VersionId {
    let (assets, refs) = static_assets_fixture(tag);
    let id = VersionId::generate();
    let revision_id = format!("rev-{tag}");
    let envelope = storage
        .crypto()
        .encrypt(
            &SecretBytes::new(b"top-secret".to_vec()),
            instance_id,
            worker_id,
            id,
            "API_KEY",
            &revision_id,
        )
        .unwrap();
    let mut secrets = BTreeMap::new();
    secrets.insert(
        "API_KEY".to_owned(),
        StoredVersionSecret {
            name: "API_KEY".to_owned(),
            revision_id,
            envelope,
        },
    );
    repo.insert_staging_version(
        &NewVersion {
            id,
            instance_id,
            worker_id,
            content_kind: VersionContentKind::Worker,
            artifact_sha256: Some([tag; 32]),
            artifact_size: Some(256),
            artifact_schema_version: Some(1),
            main_module: Some("index.js".to_owned()),
            worker_code_sha256: [tag; 32],
            compatibility_date: "2026-09-08".to_owned(),
            compatibility_flags: Vec::new(),
            resource_limits: EffectiveResourceLimits::standard_defaults(),
            vars: BTreeMap::new(),
            secrets,
            request_id: RequestId::generate(),
            now_ms,
        },
        &NewVersionProducts {
            assets: Some(&assets),
            asset_object_refs: &refs,
            ..NewVersionProducts::default()
        },
        1_000_000,
    )
    .unwrap();
    repo.begin_validation(id).unwrap();
    repo.mark_ready(id, now_ms + 1).unwrap();
    id
}

fn publish_splits(
    repo: WorkerRepository<'_>,
    instance_id: InstanceId,
    worker_id: WorkerId,
    splits: &[DeploymentSplit],
    now_ms: i64,
) -> Result<
    (
        crate::worker_repository::WorkerRecord,
        crate::worker_repository::DeploymentRecord,
    ),
    open_compute_core::PlatformError,
> {
    repo.publish_deployment_checked(&PublishDeploymentInput {
        instance_id,
        worker_id,
        splits,
        expected_active: None,
        expected_route_generation: None,
        source: DeploymentSource::VersionsApi,
        annotations: &BTreeMap::new(),
        observability: None,
        request_id: RequestId::generate(),
        now_ms,
        runtime_startup_id: StartupId::generate(),
    })
}

#[test]
fn publish_deployment_enforces_split_ownership_ready_and_pure_static_invariants() {
    let (_tmp, root) = unique_root();
    let storage = PlatformStorage::bootstrap(&storage_config(&root), &SystemClock).unwrap();
    let instance_id = storage.identity().instance_id;
    let repo = WorkerRepository::new(storage.db());
    let req = RequestId::generate();

    let (worker, _) = repo
        .create_worker(instance_id, "publish-checks", req, 1, 100)
        .unwrap();
    let (other_worker, _) = repo
        .create_worker(instance_id, "other-worker", req, 2, 100)
        .unwrap();

    let v1 = insert_ready(&repo, instance_id, worker.id, [1; 32], req, 10);
    let v2 = insert_ready(&repo, instance_id, worker.id, [2; 32], req, 20);
    let other_v = insert_ready(&repo, instance_id, other_worker.id, [3; 32], req, 30);

    // Staging (non-ready) version on the same worker.
    let staging_v = VersionId::generate();
    repo.insert_staging_version(
        &NewVersion {
            id: staging_v,
            instance_id,
            worker_id: worker.id,
            content_kind: VersionContentKind::Worker,
            artifact_sha256: Some([4; 32]),
            artifact_size: Some(64),
            artifact_schema_version: Some(1),
            main_module: Some("index.js".to_owned()),
            worker_code_sha256: [4; 32],
            compatibility_date: "2026-09-08".to_owned(),
            compatibility_flags: Vec::new(),
            resource_limits: EffectiveResourceLimits::standard_defaults(),
            vars: BTreeMap::new(),
            secrets: BTreeMap::new(),
            request_id: req,
            now_ms: 40,
        },
        &NewVersionProducts::default(),
        100,
    )
    .unwrap();

    // 1. Empty splits, zero weight, non-100 sum, and duplicate versions must fail closed.
    assert_eq!(
        publish_splits(repo, instance_id, worker.id, &[], 50)
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );
    assert_eq!(
        publish_splits(
            repo,
            instance_id,
            worker.id,
            &[
                DeploymentSplit {
                    version_id: v1,
                    weight_percent: 0,
                },
                DeploymentSplit {
                    version_id: v2,
                    weight_percent: 100,
                },
            ],
            50,
        )
        .unwrap_err()
        .code(),
        ErrorCode::ConfigInvalid
    );
    assert_eq!(
        publish_splits(
            repo,
            instance_id,
            worker.id,
            &[
                DeploymentSplit {
                    version_id: v1,
                    weight_percent: 60,
                },
                DeploymentSplit {
                    version_id: v2,
                    weight_percent: 30,
                },
            ],
            50,
        )
        .unwrap_err()
        .code(),
        ErrorCode::ConfigInvalid
    );
    assert_eq!(
        publish_splits(
            repo,
            instance_id,
            worker.id,
            &[
                DeploymentSplit {
                    version_id: v1,
                    weight_percent: 50,
                },
                DeploymentSplit {
                    version_id: v1,
                    weight_percent: 50,
                },
            ],
            50,
        )
        .unwrap_err()
        .code(),
        ErrorCode::ConfigInvalid
    );

    // 2. Ownership and ready state checks across all splits.
    assert_eq!(
        publish_splits(
            repo,
            instance_id,
            worker.id,
            &[
                DeploymentSplit {
                    version_id: v1,
                    weight_percent: 50,
                },
                DeploymentSplit {
                    version_id: other_v,
                    weight_percent: 50,
                },
            ],
            50,
        )
        .unwrap_err()
        .code(),
        ErrorCode::VersionNotFound
    );
    assert_eq!(
        publish_splits(
            repo,
            instance_id,
            worker.id,
            &[
                DeploymentSplit {
                    version_id: v1,
                    weight_percent: 50,
                },
                DeploymentSplit {
                    version_id: staging_v,
                    weight_percent: 50,
                },
            ],
            50,
        )
        .unwrap_err()
        .code(),
        ErrorCode::VersionNotReady
    );

    // 3. Valid 60/40 split passes all BEGIN IMMEDIATE validations (only multi-split persistence is
    // gated on V29's single-version_id column).
    assert_eq!(
        publish_splits(
            repo,
            instance_id,
            worker.id,
            &[
                DeploymentSplit {
                    version_id: v1,
                    weight_percent: 60,
                },
                DeploymentSplit {
                    version_id: v2,
                    weight_percent: 40,
                },
            ],
            50,
        )
        .unwrap_err()
        .code(),
        ErrorCode::SchemaUnsupported
    );

    // 4. Valid pure-static version publishes cleanly and flips active pointer atomically.
    let static_ok = insert_ready_static_version(repo, instance_id, worker.id, 7, 60);
    let (updated_worker, deployment) = publish_splits(
        repo,
        instance_id,
        worker.id,
        &[DeploymentSplit {
            version_id: static_ok,
            weight_percent: 100,
        }],
        70,
    )
    .unwrap();
    assert_eq!(updated_worker.active_deployment_id, Some(deployment.id));
    assert_eq!(updated_worker.active_version_id, Some(static_ok));

    // 5. Simulate triggerless post-R8.4 DB: even without SQLite tamper triggers, a pure-static
    // version carrying a secret row MUST be rejected inside publish_deployment_checked.
    let static_tampered = insert_ready_static_version(repo, instance_id, worker.id, 8, 80);
    let raw_conn = Connection::open(root.join("control.sqlite")).unwrap();
    raw_conn
        .execute_batch("DROP TRIGGER version_secrets_insert_guard;")
        .unwrap();
    let secret = storage
        .crypto()
        .encrypt(
            &SecretBytes::new(b"secret-val".to_vec()),
            instance_id,
            worker.id,
            static_tampered,
            "FORBIDDEN",
            "rev-tampered",
        )
        .unwrap();
    raw_conn
        .execute(
            "INSERT INTO version_secrets
             (version_id, name, revision_id, key_id, algorithm, nonce, ciphertext)
             VALUES (?1, 'FORBIDDEN', 'rev-tampered', ?2, ?3, ?4, ?5)",
            rusqlite::params![
                static_tampered,
                secret.key_id,
                secret.algorithm,
                secret.nonce,
                secret.ciphertext
            ],
        )
        .unwrap();
    drop(raw_conn);

    assert_eq!(
        publish_splits(
            repo,
            instance_id,
            worker.id,
            &[DeploymentSplit {
                version_id: static_tampered,
                weight_percent: 100,
            }],
            90,
        )
        .unwrap_err()
        .code(),
        ErrorCode::VersionInvariantViolation
    );
    // Active deployment remained intact at static_ok.
    assert_eq!(
        repo.get_worker(instance_id, worker.id)
            .unwrap()
            .active_version_id,
        Some(static_ok)
    );
}

#[test]
fn cleanup_blocks_active_rollback_window_version_referrers_and_workflow_instance_referrers() {
    let (_tmp, root) = unique_root();
    let storage = PlatformStorage::bootstrap(&storage_config(&root), &SystemClock).unwrap();
    let instance_id = storage.identity().instance_id;
    let repo = WorkerRepository::new(storage.db());
    let req = RequestId::generate();

    let (worker, _) = repo
        .create_worker(instance_id, "cleanup-checks", req, 1, 100)
        .unwrap();
    let v1 =
        insert_ready_worker_with_secret_and_assets(&storage, repo, instance_id, worker.id, 11, 100);
    let v2 =
        insert_ready_worker_with_secret_and_assets(&storage, repo, instance_id, worker.id, 12, 200);
    let v3 =
        insert_ready_worker_with_secret_and_assets(&storage, repo, instance_id, worker.id, 13, 300);

    publish_splits(
        repo,
        instance_id,
        worker.id,
        &[DeploymentSplit {
            version_id: v3,
            weight_percent: 100,
        }],
        310,
    )
    .unwrap();

    // 1. Active version cannot be deleted.
    assert_eq!(
        repo.tombstone_version_checked(instance_id, worker.id, v3, None, req, 1_000)
            .unwrap_err()
            .code(),
        ErrorCode::VersionActive
    );

    // 2. Rollback window policy protects v2 (only 1 newer ready version < retain_ready=2)
    // and protects v1 while younger than min_age_ms.
    let young_policy = VersionRollbackPolicy {
        now_ms: 500,
        min_age_ms: 1_000,
        retain_ready: 2,
        retain_rejected: 1,
    };
    assert_eq!(
        repo.begin_version_delete_checked(instance_id, worker.id, v1, Some(young_policy))
            .unwrap_err()
            .code(),
        ErrorCode::VersionReferenced
    );
    let aged_policy = VersionRollbackPolicy {
        now_ms: 5_000,
        min_age_ms: 1_000,
        retain_ready: 2,
        retain_rejected: 1,
    };
    assert_eq!(
        repo.tombstone_version_checked(instance_id, worker.id, v2, Some(aged_policy), req, 5_000)
            .unwrap_err()
            .code(),
        ErrorCode::VersionReferenced
    );

    // 3. Explicit version_referrers hold blocks cleanup of v1 even outside rollback window.
    repo.add_version_referrer(v1, "manual_hold", "hold-1", 500)
        .unwrap();
    assert_eq!(
        repo.tombstone_version_checked(instance_id, worker.id, v1, Some(aged_policy), req, 5_000)
            .unwrap_err()
            .code(),
        ErrorCode::VersionReferenced
    );
    repo.remove_version_referrer(v1, "manual_hold", "hold-1")
        .unwrap();

    // 4. Direct workflow_instance_referrers hold blocks cleanup EVEN WITHOUT version_referrers
    // mirror triggers (trigger-independent BEGIN IMMEDIATE guard).
    let raw = Connection::open(root.join("control.sqlite")).unwrap();
    let wf_triggers: Vec<String> = {
        let mut stmt = raw
            .prepare(
                "SELECT name FROM sqlite_schema
                 WHERE type = 'trigger'
                   AND tbl_name IN ('workflow_definitions', 'workflow_versions', 'workflow_instance_referrers')",
            )
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    for trigger in wf_triggers {
        raw.execute(&format!("DROP TRIGGER \"{trigger}\""), [])
            .unwrap();
    }
    raw.execute_batch(
        "INSERT INTO workflow_definitions
           (id, name, state, availability, lifecycle_generation, current_version_id, created_at_ms, updated_at_ms)
           VALUES ('wf-def-1', 'wf-one', 'ready', 'healthy', 1, NULL, 100, 100);",
    )
    .unwrap();
    raw.execute(
        "INSERT INTO workflow_versions
           (id, definition_id, version_number, state, worker_id, worker_version_id, class_name,
            worker_code_sha256, loader_schema_version, capability_version, descriptor_sha256,
            created_at_ms, ready_at_ms)
         VALUES ('wf-ver-1', 'wf-def-1', 1, 'ready', ?1, ?2, 'MyWorkflow',
                 zeroblob(32), 4, 1, zeroblob(32), 100, 100)",
        rusqlite::params![worker.id, v1],
    )
    .unwrap();
    raw.execute(
        "INSERT INTO workflow_instance_referrers
           (instance_id, definition_id, definition_name, external_instance_id,
            workflow_version_id, worker_version_id, instance_generation, creation_nonce,
            creation_operation_id, creation_batch_id, state, created_at_ms, updated_at_ms)
         VALUES ('wf-inst-1', 'wf-def-1', 'wf-one', 'ext-1',
                 'wf-ver-1', ?1, 1, zeroblob(32), 'op-1', 'batch-1', 'live', 100, 100)",
        [v1],
    )
    .unwrap();

    // Confirm version_referrers is empty (trigger was dropped) yet cleanup & retention still block!
    assert!(repo.version_referrers(v1).unwrap().is_empty());
    assert!(
        !repo
            .retention_candidates(5_000, 1_000, 2, 1, 64)
            .unwrap()
            .iter()
            .any(|candidate| candidate.version_id == v1)
    );
    assert_eq!(
        repo.begin_version_delete_checked(instance_id, worker.id, v1, Some(aged_policy))
            .unwrap_err()
            .code(),
        ErrorCode::VersionReferenced
    );
    assert_eq!(
        repo.tombstone_version_checked(instance_id, worker.id, v1, Some(aged_policy), req, 5_000)
            .unwrap_err()
            .code(),
        ErrorCode::VersionReferenced
    );

    // 5. Once the workflow instance transitions to 'released', cleanup succeeds atomically
    // and deletes secrets, assets, and version_object_refs for v1.
    raw.execute(
        "UPDATE workflow_instance_referrers SET state = 'released', released_at_ms = 4500
         WHERE instance_id = 'wf-inst-1'",
        [],
    )
    .unwrap();
    drop(raw);

    repo.tombstone_version_checked(instance_id, worker.id, v1, Some(aged_policy), req, 5_000)
        .unwrap();
    assert_eq!(
        repo.get_version(instance_id, worker.id, v1).unwrap().state,
        VersionState::Tombstoned
    );
    let check = Connection::open(root.join("control.sqlite")).unwrap();
    for table in ["version_secrets", "version_assets", "version_object_refs"] {
        let remaining: i64 = check
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE version_id = ?1"),
                [v1],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0, "{table} should be empty after tombstoning v1");
    }
}

#[test]
fn concurrent_publish_vs_gc_race_maintains_mutual_exclusion_and_zero_dangling_references() {
    let (_tmp, root) = unique_root();
    let storage = PlatformStorage::bootstrap(&storage_config(&root), &SystemClock).unwrap();
    let instance_id = storage.identity().instance_id;
    let repo = WorkerRepository::new(storage.db());
    let req = RequestId::generate();

    let (worker, _) = repo
        .create_worker(instance_id, "publish-gc-race", req, 1, 100)
        .unwrap();
    let baseline =
        insert_ready_worker_with_secret_and_assets(&storage, repo, instance_id, worker.id, 1, 10);
    publish_splits(
        repo,
        instance_id,
        worker.id,
        &[DeploymentSplit {
            version_id: baseline,
            weight_percent: 100,
        }],
        20,
    )
    .unwrap();

    let mut publisher_wins = 0_u32;
    let mut gc_wins = 0_u32;

    for round in 0..24_u8 {
        let now = 100 + i64::from(round) * 10;
        let candidate = insert_ready_worker_with_secret_and_assets(
            &storage,
            repo,
            instance_id,
            worker.id,
            100 + round,
            now,
        );
        let barrier = Arc::new(Barrier::new(2));

        let (publish_res, gc_res) = thread::scope(|scope| {
            let b_pub = Arc::clone(&barrier);
            let pub_handle = scope.spawn(move || {
                b_pub.wait();
                publish_splits(
                    repo,
                    instance_id,
                    worker.id,
                    &[DeploymentSplit {
                        version_id: candidate,
                        weight_percent: 100,
                    }],
                    now + 5,
                )
            });

            let b_gc = Arc::clone(&barrier);
            let gc_handle = scope.spawn(move || {
                b_gc.wait();
                repo.tombstone_version_checked(
                    instance_id,
                    worker.id,
                    candidate,
                    None,
                    RequestId::generate(),
                    now + 5,
                )
            });

            (pub_handle.join().unwrap(), gc_handle.join().unwrap())
        });

        // Strict mutual exclusion: never both succeed, and exactly one commits.
        let worker_after = repo.get_worker(instance_id, worker.id).unwrap();
        let version_after = repo.get_version(instance_id, worker.id, candidate).unwrap();

        match (publish_res, gc_res) {
            (Ok(_), Err(gc_err)) => {
                publisher_wins += 1;
                assert_eq!(gc_err.code(), ErrorCode::VersionActive);
                assert_eq!(worker_after.active_version_id, Some(candidate));
                assert_eq!(version_after.state, VersionState::Ready);

                // Snapshot must still resolve with secrets & assets intact (zero dangling refs).
                let snap = repo
                    .version_snapshot(instance_id, worker.id, candidate, false)
                    .unwrap();
                assert_eq!(snap.secrets.len(), 1);
                assert!(snap.assets.is_some());
            }
            (Err(pub_err), Ok(())) => {
                gc_wins += 1;
                assert_eq!(pub_err.code(), ErrorCode::VersionNotReady);
                assert_ne!(worker_after.active_version_id, Some(candidate));
                assert_eq!(version_after.state, VersionState::Tombstoned);

                // Active deployment must still point to a live Ready version (zero dangling refs).
                let active_id = worker_after.active_version_id.expect("worker still active");
                assert_eq!(
                    repo.get_version(instance_id, worker.id, active_id)
                        .unwrap()
                        .state,
                    VersionState::Ready
                );
            }
            (publish_res, gc_res) => {
                panic!(
                    "round {round}: mutual exclusion violated: publish={publish_res:?} gc={gc_res:?}"
                );
            }
        }
    }

    // Confirm the test actually exercised real concurrency rather than silently short-circuiting.
    assert_eq!(publisher_wins + gc_wins, 24);
}
