use super::*;

#[tokio::test]
async fn official_stats_aggregate_multiple_pages_and_preserve_job_claims() {
    let mut fixture = SearchBehaviorFixture::create().await;
    Arc::get_mut(&mut fixture.service).unwrap().metrics = Some(Arc::new(
        MetricsRegistry::new(&MetricsConfig::default(), "test", "workerd").unwrap(),
    ));
    let record = fixture.create_instance("stats");
    let metadata = br#"{"category":"guide"}"#;
    for index in 0..101 {
        let id = format!("item-{index:03}");
        fixture.seed_item(
            &record,
            &id,
            &format!("{id}.txt"),
            metadata,
            &[(&id, "alpha")],
        );
    }
    let (store, inspection) = fixture.service.open_store(&record).unwrap();
    for id in [
        "retry",
        "failed",
        "claimed",
        "cancelling",
        "cancelled",
        "queued",
    ] {
        store
            .enqueue_item_generation(
                id,
                &NewAiSearchItemGeneration {
                    item_id: id,
                    key: id,
                    source: "builtin",
                    generation: 1,
                    index_generation: inspection.active_index_generation,
                    object_key: &format!("system/test/{id}"),
                    object_sha256: Sha256::digest(id).into(),
                    object_size: 7,
                    content_type: "text/plain",
                    metadata_json: b"{}",
                    now_ms: 1,
                },
            )
            .unwrap();
        if id == "cancelled" {
            assert!(store.request_cancel(id, 2).unwrap());
            continue;
        }
        if id == "queued" {
            break;
        }
        let claim = store.claim_due_job(1, 60_000).unwrap().unwrap();
        assert_eq!(claim.job_id, id);
        if id == "cancelling" {
            assert!(store.request_cancel(id, 2).unwrap());
        } else if id != "claimed" {
            assert!(
                store
                    .fail_claim(&claim, id == "retry", i64::MAX, 2, "TEST_FAILURE")
                    .unwrap()
            );
        }
    }

    let mock = &fixture._runtime._mock;
    mock.clear_recorded();
    let expected = json!({
        "queued": 2, "running": 1, "completed": 101, "error": 1,
        "skipped": 2, "outdated": 0, "degraded": false,
        "file_embed_errors": {}, "index_source_errors": {},
        "last_activity": timestamp(record.resource.updated_at_ms).unwrap(),
        "engine": {
            "r2": {"payloadSizeBytes": 143, "metadataSizeBytes": 101 * metadata.len() + 12, "objectCount": 107},
            "vectorize": {"vectorsCount": 101, "dimensions": 0}
        }
    });
    for _ in 0..2 {
        let result = fixture
            .service
            .official_call(
                record.resource.instance_id,
                &fixture.namespace.name,
                RequestId::generate(),
                "instance.stats",
                Some("stats"),
                json!({}),
            )
            .await
            .unwrap();
        assert_eq!(result, expected);
    }
    let (_, total) = store.list_jobs(0, 100).unwrap();
    assert_eq!(total, 107);
    for (id, state) in [
        ("retry", "retry_wait"),
        ("failed", "error"),
        ("claimed", "claimed"),
        ("queued", "queued"),
        ("cancelled", "cancelled"),
        ("cancelling", "cancelling"),
    ] {
        assert_eq!(store.get_job(id).unwrap().unwrap().state, state);
    }
    assert!(mock.recorded().is_empty());
}

#[tokio::test]
async fn stats_reject_invalid_unavailable_and_fenced_authority_without_touching_index() {
    let fixture = SearchBehaviorFixture::create().await;
    let record = fixture.create_instance("docs");
    fixture.seed_item(
        &record,
        "item",
        "keep.txt",
        b"{}",
        &[("chunk", "keep this")],
    );
    let account = record.resource.instance_id;
    let id = record.resource.id;
    let repository = ResourceRepository::new(fixture.storage().db());
    let namespace = fixture.namespace_authority();
    let direct = fixture.authority(record.resource.clone(), BindingKind::AiSearchInstance);
    let expect_error = |authority: &Authority, instance: Option<&str>, payload, code| {
        let error = fixture
            .service
            .official_instance_stats(
                authority,
                &JsonCall {
                    operation: "instance.stats".to_owned(),
                    instance: instance.map(str::to_owned),
                    payload,
                },
            )
            .unwrap_err();
        assert_eq!(error.code(), code);
    };
    expect_error(
        &namespace,
        Some("docs"),
        json!({"extra":true}),
        ErrorCode::BindingProtocolError,
    );
    expect_error(&namespace, None, json!({}), ErrorCode::BindingProtocolError);
    expect_error(
        &direct,
        Some("docs"),
        json!({}),
        ErrorCode::BindingProtocolError,
    );
    drop(direct);

    repository
        .set_availability(
            account,
            id,
            ResourceAvailability::Unavailable,
            Some("TEST_FAILURE"),
            1,
        )
        .unwrap();
    expect_error(
        &namespace,
        Some("docs"),
        json!({}),
        ErrorCode::ResourceUnavailable,
    );
    assert_eq!(
        repository
            .get(account, id)
            .unwrap()
            .availability_code
            .as_deref(),
        Some("TEST_FAILURE")
    );
    repository
        .set_availability(account, id, ResourceAvailability::Healthy, None, 2)
        .unwrap();

    fixture
        .pins
        .fence_and_wait(id, Duration::from_secs(1))
        .await
        .unwrap();
    expect_error(
        &namespace,
        Some("docs"),
        json!({}),
        ErrorCode::ResourceNotReady,
    );
    assert_eq!(
        fixture.pins.try_pin(id).err().unwrap().code(),
        ErrorCode::ResourceNotReady
    );
    let search_error = fixture
        .service
        .official_call(
            account,
            &fixture.namespace.name,
            RequestId::generate(),
            "instance.search",
            Some("docs"),
            json!({"query": "keep"}),
        )
        .await
        .unwrap_err();
    assert_eq!(search_error.code(), ErrorCode::ResourceNotReady);
    let stream_error = fixture
        .service
        .official_stream(
            account,
            &fixture.namespace.name,
            RequestId::generate(),
            "instance.chatCompletions",
            Some("docs"),
            json!({"stream": true, "messages": [{"role": "user", "content": "keep"}]}),
        )
        .await
        .unwrap_err();
    assert_eq!(stream_error.code(), ErrorCode::ResourceNotReady);
    assert_eq!(fixture.pins.count(fixture.namespace.id), 1);
    fixture.pins.unfence(id);

    let stats = fixture
        .service
        .official_call(
            account,
            &fixture.namespace.name,
            RequestId::generate(),
            "instance.stats",
            Some("docs"),
            json!({}),
        )
        .await
        .unwrap();
    assert_eq!(stats["completed"], 1);
    assert_eq!(stats["engine"]["vectorize"]["vectorsCount"], 1);
    assert_eq!(
        repository.get(account, id).unwrap().spec_generation,
        record.resource.spec_generation
    );
}

#[tokio::test]
async fn r2_source_authority_rejections_preserve_schedule_and_maintenance_reconciles_due_scan() {
    let mut fixture = SearchBehaviorFixture::create().await;
    let bucket = fixture.create_r2_bucket("stats-source").await;
    let account = fixture._runtime.account;
    let catalog = AiSearchCatalog::new(fixture._runtime.storage.db());
    let create = |payload| JsonCall {
        operation: "namespace.create".to_owned(),
        instance: None,
        payload,
    };
    let update = |payload| JsonCall {
        operation: "instance.update".to_owned(),
        instance: Some("source-index".to_owned()),
        payload,
    };
    let config = json!({
        "id": "source-index", "type": "r2", "source": "stats-source", "sync_interval": 900,
        "index_method": {"vector": false, "keyword": true},
        "indexing_options": {"keyword_tokenizer": "porter"}
    });
    let mut bad_token = config.clone();
    bad_token["token_id"] = json!("11111111-1111-4111-8111-111111111111");
    let mut missing_bucket = config.clone();
    missing_bucket["source"] = json!("missing-source");
    for payload in [bad_token.clone(), missing_bucket] {
        let error = fixture
            .service
            .namespace_create(&fixture.namespace_authority(), create(payload))
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::ResourceNotFound);
        assert!(catalog.list_ready_instances().unwrap().is_empty());
    }
    let backing = Arc::get_mut(&mut fixture.service)
        .unwrap()
        .r2_objects
        .take();
    let error = fixture
        .service
        .namespace_create(&fixture.namespace_authority(), create(config.clone()))
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::ResourceUnavailable);
    assert!(catalog.list_ready_instances().unwrap().is_empty());
    Arc::get_mut(&mut fixture.service).unwrap().r2_objects = backing;

    let namespace = fixture.namespace_authority();
    fixture
        .service
        .namespace_create(&namespace, create(config))
        .unwrap();
    let record = catalog
        .get_instance_by_key(account, fixture.namespace.id, "source-index")
        .unwrap();
    assert_eq!(
        record.r2_source.as_ref().unwrap().bucket_resource_id,
        bucket.id
    );
    let (store, before) = fixture.service.open_store(&record).unwrap();
    let paths = AiSearchPaths::open(fixture.storage().data_dir().root()).unwrap();
    let sqlite = rusqlite::Connection::open(
        paths
            .instance_dir(account, record.resource.id)
            .join("data.sqlite"),
    )
    .unwrap();
    let next_due = || {
        sqlite
            .query_row("SELECT next_due_at_ms FROM source_sync_state", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
    };
    let initial_due = next_due();
    for (patch, code) in [
        (
            json!({"token_id": bad_token["token_id"]}),
            ErrorCode::ResourceNotFound,
        ),
        (
            json!({"source": "other-source"}),
            ErrorCode::BindingCapabilityUnsupported,
        ),
    ] {
        let error = fixture
            .service
            .instance_update(&namespace, update(patch))
            .await
            .unwrap_err();
        assert_eq!(error.code(), code);
    }
    let after = store.inspect().unwrap();
    assert_eq!(after.public_config_json, before.public_config_json);
    assert_eq!(after.config_generation, before.config_generation);
    assert_eq!(next_due(), initial_due);

    fixture.service.maintenance_once().await.unwrap();
    assert_eq!(store.list_jobs(0, 10).unwrap().1, 1);
    fixture
        .service
        .instance_update(
            &namespace,
            update(json!({"sync_interval": 1800, "source_params": {"prefix": "docs/"}})),
        )
        .await
        .unwrap();
    assert!(next_due() > initial_due);
    let (jobs, total) = store.list_jobs(0, 10).unwrap();
    assert_eq!(total, 2);
    assert!(jobs.iter().all(|job| job.state == "completed"));

    fixture
        .service
        .instance_update(&namespace, update(json!({"paused": true})))
        .await
        .unwrap();
    sqlite
        .execute("UPDATE source_sync_state SET next_due_at_ms=0", [])
        .unwrap();
    fixture.service.maintenance_once().await.unwrap();
    assert_eq!(next_due(), 0);
    assert_eq!(store.list_jobs(0, 10).unwrap().1, 2);
    fixture
        .service
        .instance_update(&namespace, update(json!({"paused": false})))
        .await
        .unwrap();
    fixture.service.maintenance_once().await.unwrap();
    let (jobs, total) = store.list_jobs(0, 10).unwrap();
    assert_eq!(total, 3);
    assert!(jobs.iter().all(|job| job.state == "completed"));
    assert!(next_due() > 0);

    let current_generation = store.inspect().unwrap().active_index_generation;
    fixture
        .service
        .instance_update(
            &namespace,
            update(json!({
                "custom_metadata": [{"field_name": "category", "data_type": "text"}]
            })),
        )
        .await
        .unwrap();
    let (jobs, total) = store.list_jobs(0, 10).unwrap();
    assert_eq!(total, 4);
    assert!(jobs.iter().all(|job| job.state == "completed"));
    assert_eq!(
        store.inspect().unwrap().active_index_generation,
        current_generation + 1
    );
    assert_eq!(store.list_items(0, 10).unwrap().1, 0);
}

#[tokio::test]
async fn official_namespace_cannot_resolve_manual_source_and_rejected_creates_leave_no_child() {
    let fixture = SearchBehaviorFixture::create().await;
    let namespace = fixture.namespace_authority();
    let catalog = AiSearchCatalog::new(fixture.storage().db());
    let account = fixture._runtime.account;
    let config = json!({
        "id": "manual", "index_method": {"vector": false, "keyword": true},
        "indexing_options": {"keyword_tokenizer": "porter"}
    });
    let create = |provider, config| JsonCall {
        operation: "namespace.openComputeCreateManual".to_owned(),
        instance: None,
        payload: json!({"providerId": provider, "config": config}),
    };
    let mut conflicting = config.clone();
    conflicting["source"] = json!("some-bucket");
    for (call, code) in [
        (
            create("missing", config.clone()),
            ErrorCode::ResourceNotFound,
        ),
        (
            create("fixture-manual", conflicting),
            ErrorCode::BindingProtocolError,
        ),
    ] {
        let error = fixture
            .service
            .namespace_open_compute_create_manual(&namespace, call)
            .unwrap_err();
        assert_eq!(error.code(), code);
        assert!(catalog.list_ready_instances().unwrap().is_empty());
    }
    fixture
        .service
        .namespace_open_compute_create_manual(&namespace, create("fixture-manual", config))
        .unwrap();
    let record = catalog
        .get_instance_by_key(account, fixture.namespace.id, "manual")
        .unwrap();
    let (store, before) = fixture.service.open_store(&record).unwrap();

    for (operation, instance, code) in [
        (
            "instance.stats",
            Some("manual"),
            ErrorCode::ResourceUnavailable,
        ),
        (
            "namespace.openComputeCreateManual",
            None,
            ErrorCode::BindingCapabilityUnsupported,
        ),
    ] {
        let error = fixture
            .service
            .official_call(
                account,
                &fixture.namespace.name,
                RequestId::generate(),
                operation,
                instance,
                json!({}),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), code);
    }
    let visible = fixture
        .service
        .official_call(
            account,
            &fixture.namespace.name,
            RequestId::generate(),
            "namespace.list",
            None,
            json!({}),
        )
        .await
        .unwrap();
    assert_eq!(visible["result"], json!([]));
    assert_eq!(visible["result_info"]["total_count"], 0);
    let after = store.inspect().unwrap();
    assert_eq!(after.config_generation, before.config_generation);
    assert_eq!(after.public_config_json, before.public_config_json);
    assert_eq!(catalog.list_ready_instances().unwrap().len(), 1);
}

#[tokio::test]
async fn namespace_operations_reject_child_selectors_and_list_ties_stably() {
    let fixture = SearchBehaviorFixture::create().await;
    let account = fixture._runtime.account;
    let create_at_same_time = |key: &str| {
        let input: AiSearchCreateInput = serde_json::from_value(json!({
            "id": key,
            "index_method": {"vector": false, "keyword": true},
            "indexing_options": {"keyword_tokenizer": "porter"}
        }))
        .unwrap();
        let prepared = input.prepare(&fixture.service.ai).unwrap();
        let driver = AiSearchInstanceResourceDriver::new(
            fixture.storage(),
            AiSearchInstanceSpec {
                namespace_resource_id: fixture.namespace.id,
                instance_key: key.to_owned(),
                public_config_json: prepared.public_config_json,
                model_contract_json: prepared.model_contract_json,
                model_contract_sha256: prepared.model_contract_sha256,
                dimensions: prepared.dimensions,
                vector_enabled: prepared.vector_enabled,
                keyword_enabled: prepared.keyword_enabled,
                r2_source: None,
                manual_source: None,
            },
            fixture.storage().sqlite_busy_timeout_ms(),
        );
        let result = ResourceController::new(fixture.storage(), fixture.pins.clone(), driver)
            .create(&CreateResourceRequest {
                instance_id: account,
                kind: BindingKind::AiSearchInstance,
                name: format!("{}:{key}", fixture.namespace.id),
                idempotency_key: format!("stable-list-{key}"),
                driver_schema_version: open_compute_storage::ai_search::AI_SEARCH_SCHEMA_VERSION,
                request_id: RequestId::generate(),
                now_ms: 1,
            })
            .unwrap();
        match result {
            CreateResourceOutcome::Applied(result) => result.resource_id,
            CreateResourceOutcome::Replay(_) => panic!("first instance create replayed"),
        }
    };
    let first = create_at_same_time("first");
    let second = create_at_same_time("second");
    for (operation, payload) in [
        ("namespace.list", json!({})),
        ("namespace.create", json!({"id": "unexpected"})),
        ("namespace.delete", json!({"instance": "second"})),
    ] {
        let error = fixture
            .service
            .official_call(
                account,
                &fixture.namespace.name,
                RequestId::generate(),
                operation,
                Some("first"),
                payload,
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::BindingProtocolError);
    }
    let namespace = fixture.namespace_authority();
    let error = fixture
        .service
        .namespace_open_compute_create_manual(
            &namespace,
            JsonCall {
                operation: "namespace.openComputeCreateManual".to_owned(),
                instance: Some("first".to_owned()),
                payload: json!({"providerId": "fixture-manual", "config": {"id": "unexpected"}}),
            },
        )
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::BindingProtocolError);

    let mut expected = [(first, "first"), (second, "second")];
    expected.sort_by_key(|(id, _)| id.to_string());
    for (index, (_, key)) in expected.into_iter().enumerate() {
        let result = fixture
            .service
            .official_call(
                account,
                &fixture.namespace.name,
                RequestId::generate(),
                "namespace.list",
                None,
                json!({"per_page": 1, "page": index + 1}),
            )
            .await
            .unwrap();
        assert_eq!(result["result_info"]["total_count"], 2);
        assert_eq!(result["result"].as_array().unwrap().len(), 1);
        assert_eq!(result["result"][0]["id"], key);
        assert_eq!(result["result"][0]["status"], "ready");
    }
}
