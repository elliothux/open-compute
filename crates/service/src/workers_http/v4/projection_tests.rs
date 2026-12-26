use super::*;

#[test]
fn binding_kinds_and_named_projection_cover_the_closed_day1_set() {
    for (kind, expected) in [
        (BindingKind::KvNamespace, "kv_namespace"),
        (BindingKind::R2Bucket, "r2_bucket"),
        (BindingKind::D1Database, "d1"),
        (BindingKind::DoNamespace, "durable_object_namespace"),
        (BindingKind::VectorizeIndex, "vectorize"),
        (BindingKind::AiSearchNamespace, "ai_search_namespace"),
        (BindingKind::AiSearchInstance, "ai_search"),
        (BindingKind::QueueProducer, "queue"),
        (BindingKind::Workflow, "workflow"),
    ] {
        assert_eq!(wrangler_kind(kind), expected);
    }
    assert_eq!(
        named_binding("BINDING", "r2_bucket", "bucket_name", "assets"),
        serde_json::json!({
            "name":"BINDING",
            "type":"r2_bucket",
            "bucket_name":"assets"
        })
    );
    assert_eq!(invariant().code(), ErrorCode::VersionInvariantViolation);
}

#[tokio::test]
async fn public_bindings_projects_script_name_only_for_cross_script_do_and_workflow() {
    use open_compute_core::{
        BindingId, CanonicalBindingConfig, CanonicalPermissions, RequestId, VersionId,
    };
    use open_compute_storage::bindings::NewVersionBinding;
    use open_compute_storage::durable_objects::DurableObjectMigrationPlan;
    use open_compute_storage::worker_repository::{
        EffectiveResourceLimits, NewVersion, NewVersionProducts, VersionContentKind,
    };
    use std::collections::BTreeMap;

    let (_temp, _mock, state, account, storage) =
        crate::tests::initialized_worker_http_fixture().await;
    let api = state.worker_api();
    let authority = V4InstanceContext::new(account, 1);
    let workers = WorkerRepository::new(storage.db());
    let do_repo = DurableObjectRepository::new(&storage);
    let wf_repo = WorkflowRepository::new(storage.db());

    let producer = workers
        .create_worker(
            account,
            "producer-script",
            RequestId::generate(),
            1,
            1_000_000,
        )
        .unwrap()
        .0;
    let caller = workers
        .create_worker(
            account,
            "caller-script",
            RequestId::generate(),
            2,
            1_000_000,
        )
        .unwrap()
        .0;

    let do_plan = DurableObjectMigrationPlan {
        declarative: false,
        old_tag: None,
        new_tag: "proj-v1".to_owned(),
        new_sqlite_classes: vec!["Counter".to_owned()],
        renamed_classes: Vec::new(),
        deleted_classes: Vec::new(),
    };
    do_repo
        .prepare_worker_migration(account, producer.id, &do_plan, 3)
        .unwrap();
    let do_ns = do_repo
        .namespace_for_worker_upload(account, producer.id, "Counter", Some("proj-v1"))
        .unwrap();
    let producer_v1 = VersionId::generate();
    let wf_def = wf_repo
        .create_definition(account, "proj-orders", 4)
        .unwrap();
    workers
        .insert_staging_version(
            &NewVersion {
                id: producer_v1,
                instance_id: account,
                worker_id: producer.id,
                content_kind: VersionContentKind::Worker,
                artifact_sha256: Some([1; 32]),
                artifact_size: Some(1),
                artifact_schema_version: Some(1),
                main_module: Some("index.js".to_owned()),
                worker_code_sha256: [2; 32],
                compatibility_date: "2026-09-08".to_owned(),
                compatibility_flags: Vec::new(),
                resource_limits: EffectiveResourceLimits::standard_defaults(),
                vars: BTreeMap::new(),
                secrets: BTreeMap::new(),
                request_id: RequestId::generate(),
                now_ms: 5,
            },
            &NewVersionProducts {
                bindings: &[NewVersionBinding {
                    id: BindingId::generate(),
                    name: "SELF_DO".to_owned(),
                    kind: BindingKind::DoNamespace,
                    resource_id: do_ns.resource.id,
                    resource_spec_generation: 1,
                    capability_version: 1,
                    permissions_json: serde_json::to_vec(&CanonicalPermissions::default()).unwrap(),
                    config_json: serde_json::to_vec(&CanonicalBindingConfig::default()).unwrap(),
                    descriptor_sha256: [3; 32],
                }],
                durable_object_migration: Some(&do_plan),
                ..NewVersionProducts::default()
            },
            1_000_000,
        )
        .unwrap();
    workers.begin_validation(producer_v1).unwrap();
    workers
        .mark_ready_with_durable_object_migration(producer_v1, producer.id, &do_plan, 6)
        .unwrap();
    let wf_v1 = wf_repo
        .stage_version(account, wf_def.id, producer_v1, "OrderFlow", 7)
        .unwrap();
    wf_repo
        .finish_version(account, wf_v1.target.workflow_version_id, true, 8)
        .unwrap();

    // Same-script DO projection omits script_name.
    let producer_snapshot = workers
        .version_snapshot(account, producer.id, producer_v1, false)
        .unwrap();
    let producer_projected = public_bindings(api, &authority, &producer_snapshot).unwrap();
    let self_do = producer_projected
        .iter()
        .find(|value| value["name"] == "SELF_DO")
        .unwrap();
    assert_eq!(self_do["type"], "durable_object_namespace");
    assert_eq!(self_do["class_name"], "Counter");
    assert!(self_do.get("script_name").is_none());

    // Cross-script DO and Workflow projections include owner script_name.
    let caller_v1 = VersionId::generate();
    let wf_binding = wf_repo
        .prepare_binding(
            account,
            caller_v1,
            "REMOTE_WF",
            wf_def.id,
            "OrderFlow",
            None,
            None,
            Vec::new(),
            9,
        )
        .unwrap();
    workers
        .insert_staging_version(
            &NewVersion {
                id: caller_v1,
                instance_id: account,
                worker_id: caller.id,
                content_kind: VersionContentKind::Worker,
                artifact_sha256: Some([4; 32]),
                artifact_size: Some(1),
                artifact_schema_version: Some(1),
                main_module: Some("index.js".to_owned()),
                worker_code_sha256: [5; 32],
                compatibility_date: "2026-09-08".to_owned(),
                compatibility_flags: Vec::new(),
                resource_limits: EffectiveResourceLimits::standard_defaults(),
                vars: BTreeMap::new(),
                secrets: BTreeMap::new(),
                request_id: RequestId::generate(),
                now_ms: 10,
            },
            &NewVersionProducts {
                bindings: &[NewVersionBinding {
                    id: BindingId::generate(),
                    name: "REMOTE_DO".to_owned(),
                    kind: BindingKind::DoNamespace,
                    resource_id: do_ns.resource.id,
                    resource_spec_generation: 1,
                    capability_version: 1,
                    permissions_json: serde_json::to_vec(&CanonicalPermissions::default()).unwrap(),
                    config_json: serde_json::to_vec(&CanonicalBindingConfig::default()).unwrap(),
                    descriptor_sha256: [6; 32],
                }],
                workflow_bindings: &[wf_binding],
                ..NewVersionProducts::default()
            },
            1_000_000,
        )
        .unwrap();
    workers.begin_validation(caller_v1).unwrap();
    workers.mark_ready(caller_v1, 11).unwrap();

    let caller_snapshot = workers
        .version_snapshot(account, caller.id, caller_v1, false)
        .unwrap();
    let caller_projected = public_bindings(api, &authority, &caller_snapshot).unwrap();
    let remote_do = caller_projected
        .iter()
        .find(|value| value["name"] == "REMOTE_DO")
        .unwrap();
    assert_eq!(remote_do["type"], "durable_object_namespace");
    assert_eq!(remote_do["class_name"], "Counter");
    assert_eq!(remote_do["script_name"], "producer-script");
    let remote_wf = caller_projected
        .iter()
        .find(|value| value["name"] == "REMOTE_WF")
        .unwrap();
    assert_eq!(remote_wf["type"], "workflow");
    assert_eq!(remote_wf["workflow_name"], "proj-orders");
    assert_eq!(remote_wf["class_name"], "OrderFlow");
    assert_eq!(remote_wf["script_name"], "producer-script");
}
