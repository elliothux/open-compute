use super::*;
use open_compute_artifacts::Fault;

#[tokio::test]
async fn maintenance_retries_exact_object_gc_before_tombstoning() {
    let mut fixture = SearchBehaviorFixture::create().await;
    let record = fixture.create_instance("deleting");
    let account = record.resource.instance_id;
    let id = record.resource.id;
    let reference = AiSearchObjectRef::new(account, id, Sha256::digest(b"old").into(), 3).unwrap();
    let source = fixture._runtime._temp.path().join("abandoned-upload");
    std::fs::write(&source, b"old").unwrap();
    let key = fixture
        .service
        .objects
        .put_file(&reference, &source)
        .await
        .unwrap();
    let paths = AiSearchPaths::open(fixture.storage().data_dir().root()).unwrap();
    let live = paths.instance_dir(account, id);
    let (store, inspection) = fixture.service.open_store(&record).unwrap();
    store
        .enqueue_item_generation(
            "old-job",
            &NewAiSearchItemGeneration {
                item_id: "item",
                key: "old.txt",
                source: "builtin",
                generation: 1,
                index_generation: inspection.active_index_generation,
                object_key: &key,
                object_sha256: reference.sha256,
                object_size: 3,
                content_type: "text/plain",
                metadata_json: b"{}",
                now_ms: 1,
            },
        )
        .unwrap();
    store
        .reserve_ingest_intent("abandoned", "item", &key, reference.sha256, 3, 0)
        .unwrap();

    let mock = &fixture._runtime._mock;
    let db = fixture._runtime.storage.db();
    let repository = ResourceRepository::new(db);
    let catalog = AiSearchCatalog::new(db);
    let healthy_peer = fixture.create_instance("healthy-peer");
    repository
        .set_availability(
            account,
            healthy_peer.resource.id,
            ResourceAvailability::Unavailable,
            Some("PREVIOUS_FAILURE"),
            1,
        )
        .unwrap();
    Arc::get_mut(&mut fixture.service).unwrap().snapshot_pins = Arc::new(SnapshotPins::Verified {
        artifact_refs: Default::default(),
        object_keys: [key.clone()].into(),
    });

    mock.clear_recorded();
    let error = fixture
        .service
        .namespace_delete(
            &fixture.namespace_authority(),
            JsonCall {
                operation: "namespace.delete".to_owned(),
                instance: None,
                payload: json!({"instance": "deleting"}),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::ResourceReferenced);
    assert_eq!(
        repository.get(account, id).unwrap().state,
        ResourceState::Ready
    );
    assert_eq!(store.get_job("old-job").unwrap().unwrap().state, "queued");
    assert_eq!(store.object_references().unwrap()[0].object_key, key);
    assert!(mock.recorded().is_empty());

    fixture
        .pins
        .fence_and_wait(id, Duration::from_secs(1))
        .await
        .unwrap();
    repository.begin_delete(account, id, 1).unwrap();
    mock.clear_recorded();
    let error = fixture.service.maintenance_once().await.unwrap_err();
    assert_eq!(error.code(), ErrorCode::ResourceReferenced);
    assert!(mock.recorded().is_empty());
    assert_eq!(
        repository
            .get(account, healthy_peer.resource.id)
            .unwrap()
            .availability,
        ResourceAvailability::Healthy
    );

    let sqlite = rusqlite::Connection::open(live.join("data.sqlite")).unwrap();
    let assert_retry = |attempt| {
        let state: (String, i64, bool, i64, Vec<u8>, i64) = sqlite
            .query_row(
                "SELECT state, attempt, claim_token IS NULL AND claim_until_ms IS NULL,
                    next_attempt_at_ms - updated_at_ms, object_sha256, object_size
             FROM object_gc WHERE object_key = ?1",
                [&key],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            state,
            (
                "retry_wait".to_owned(),
                attempt,
                true,
                i64::try_from(JOB_RETRY_MS).unwrap(),
                reference.sha256.to_vec(),
                3
            )
        );
        assert!(mock.keys().contains(&key));
        assert_eq!(
            repository.get(account, id).unwrap().state,
            ResourceState::Deleting
        );
        assert_eq!(
            fixture.pins.try_pin(id).err().unwrap().code(),
            ErrorCode::ResourceNotReady
        );
        assert_eq!(
            catalog
                .get_instance(account, id)
                .unwrap()
                .model_contract_sha256,
            record.model_contract_sha256
        );
    };
    assert_retry(1);
    assert_eq!(store.get_job("old-job").unwrap().unwrap().state, "outdated");
    assert!(store.object_references().unwrap().is_empty());
    drop(store);

    let set_due_at = |due| {
        assert_eq!(
            sqlite
                .execute(
                    "UPDATE object_gc SET next_attempt_at_ms = ?1 WHERE object_key = ?2",
                    rusqlite::params![due, key]
                )
                .unwrap(),
            1
        );
    };
    set_due_at(i64::MAX);
    let error = fixture.service.maintenance_once().await.unwrap_err();
    assert_eq!(error.code(), ErrorCode::ResourceUnavailable);
    assert!(mock.recorded().is_empty());
    assert_eq!(
        repository.get(account, id).unwrap().state,
        ResourceState::Deleting
    );

    Arc::get_mut(&mut fixture.service).unwrap().snapshot_pins = Arc::new(SnapshotPins::empty());
    set_due_at(0_i64);
    mock.set_fault(Fault::DeleteFail);
    let error = fixture.service.maintenance_once().await.unwrap_err();
    assert_eq!(error.code(), ErrorCode::ArtifactUnavailable);
    assert_retry(2);

    set_due_at(0_i64);
    drop(sqlite);
    mock.set_fault(Fault::None);
    fixture.service.maintenance_once().await.unwrap();
    assert!(!mock.keys().contains(&key));
    assert!(!live.exists());
    assert!(paths.quarantine_candidates(id).unwrap().is_empty());
    assert_eq!(
        repository.get(account, id).unwrap().state,
        ResourceState::Tombstoned
    );
    assert!(catalog.list_deleting_instances().unwrap().is_empty());
    assert!(fixture.pins.try_pin(id).is_ok());
}

#[tokio::test]
async fn maintenance_recovers_availability_after_a_ready_instance_fence_clears() {
    let fixture = SearchBehaviorFixture::create().await;
    fixture.service.maintenance_once().await.unwrap();
    let record = fixture.create_instance("fenced");
    let id = record.resource.id;
    let account = record.resource.instance_id;
    let repository = ResourceRepository::new(fixture.storage().db());
    fixture.seed_item(
        &record,
        "item",
        "keep.txt",
        b"{}",
        &[("chunk", "keep this")],
    );
    let (store, before) = fixture.service.open_store(&record).unwrap();
    fixture
        .pins
        .fence_and_wait(id, Duration::from_secs(1))
        .await
        .unwrap();

    let error = fixture.service.maintenance_once().await.unwrap_err();
    assert_eq!(error.code(), ErrorCode::ResourceNotReady);
    let failed = repository.get(account, id).unwrap();
    assert_eq!(failed.state, ResourceState::Ready);
    assert_eq!(failed.availability, ResourceAvailability::Unavailable);
    assert_eq!(
        failed.availability_code.as_deref(),
        Some("AI_SEARCH_MAINTENANCE")
    );

    fixture.pins.unfence(id);
    fixture.service.maintenance_once().await.unwrap();
    let recovered = repository.get(account, id).unwrap();
    assert_eq!(recovered.availability, ResourceAvailability::Healthy);
    assert_eq!(recovered.availability_code, None);
    assert_eq!(recovered.spec_generation, record.resource.spec_generation);
    let after = store.inspect().unwrap();
    assert_eq!(
        after.active_index_generation,
        before.active_index_generation
    );
    assert_eq!(after.active_chunk_count, 1);
    assert_eq!(store.list_jobs(0, 10).unwrap().0[0].state, "completed");
}

#[tokio::test]
async fn maintenance_skips_ready_snapshot_after_instance_enters_deletion() {
    let fixture = SearchBehaviorFixture::create().await;
    let record = fixture.create_instance("transitioning");
    let account = record.resource.instance_id;
    let id = record.resource.id;
    let repository = ResourceRepository::new(fixture.storage().db());
    let lock = fixture.service.generation_lock(id).unwrap();
    let writer = lock.write_owned().await;
    let mut tick = Box::pin(fixture.service.maintenance_once());
    assert!(futures::poll!(tick.as_mut()).is_pending());

    repository.begin_delete(account, id, 1).unwrap();
    drop(writer);
    tick.await.unwrap();
    assert_eq!(
        repository.get(account, id).unwrap().state,
        ResourceState::Deleting
    );
    let paths = AiSearchPaths::open(fixture.storage().data_dir().root()).unwrap();
    assert!(paths.instance_dir(account, id).is_dir());

    fixture.service.maintenance_once().await.unwrap();
    assert_eq!(
        repository.get(account, id).unwrap().state,
        ResourceState::Tombstoned
    );
    assert!(!paths.instance_dir(account, id).exists());
}

#[tokio::test]
async fn maintenance_finishes_empty_reindex_after_catalog_update_was_interrupted() {
    let fixture = SearchBehaviorFixture::create().await;
    let record = fixture.create_instance("interrupted");
    let account = record.resource.instance_id;
    let id = record.resource.id;
    let catalog = AiSearchCatalog::new(fixture.storage().db());
    let (store, before) = fixture.service.open_store(&record).unwrap();
    let mut input: Value = serde_json::from_slice(&before.public_config_json).unwrap();
    input["index_method"]["vector"] = json!(true);
    let prepared = serde_json::from_value::<AiSearchCreateInput>(input)
        .unwrap()
        .prepare(&fixture.service.ai)
        .unwrap();
    assert_ne!(prepared.model_contract_sha256, record.model_contract_sha256);
    assert!(
        store
            .begin_full_reindex(
                before.config_generation,
                &AiSearchInstanceStorageContract {
                    resource_id: &id.to_string(),
                    model_contract_sha256: prepared.model_contract_sha256,
                    model_contract_json: &prepared.model_contract_json,
                    public_config_json: &prepared.public_config_json,
                    dimensions: prepared.dimensions,
                    vector_enabled: prepared.vector_enabled,
                    keyword_enabled: prepared.keyword_enabled,
                },
                "interrupted-reindex",
                1
            )
            .unwrap()
    );
    assert!(store.inspect().unwrap().reindex_pending);
    assert_eq!(
        catalog
            .get_instance(account, id)
            .unwrap()
            .model_contract_sha256,
        record.model_contract_sha256
    );
    drop(store);

    fixture._runtime._mock.clear_recorded();
    for _ in 0..2 {
        fixture.service.maintenance_once().await.unwrap();
        let current = catalog.get_instance(account, id).unwrap();
        assert_eq!(
            current.model_contract_sha256,
            prepared.model_contract_sha256
        );
        assert_eq!(
            current.resource.spec_generation,
            record.resource.spec_generation
        );
        assert_eq!(current.resource.availability, ResourceAvailability::Healthy);
        let (store, after) = fixture.service.open_store(&current).unwrap();
        assert_eq!(
            after.active_index_generation,
            before.active_index_generation + 1
        );
        assert_eq!(after.config_generation, before.config_generation + 1);
        assert_eq!(after.pending_job_count, 0);
        assert!(!after.reindex_pending);
        assert_eq!(store.dimensions(), 1024);
    }
    assert!(fixture._runtime._mock.recorded().is_empty());
}
