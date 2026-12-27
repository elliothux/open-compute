use super::*;

#[test]
fn descriptor_binds_every_runtime_effective_input() {
    let account = "019c0000000070008000000000000001"
        .parse::<InstanceId>()
        .unwrap();
    let worker = "019c0000-0000-7000-8000-000000000002"
        .parse::<WorkerId>()
        .unwrap();
    let version = "019c0000-0000-7000-8000-000000000003"
        .parse::<VersionId>()
        .unwrap();
    let bundle = CanonicalBundle::build(
        "index.js",
        vec![module("index.js", b"export default {}")],
        BundleLimits::default(),
    )
    .unwrap();
    let mut vars = BTreeMap::new();
    vars.insert("MODE".to_owned(), serde_json::json!({"b": 2, "a": 1}));
    let (vars, _) = canonicalize_vars(vars).unwrap();
    let descriptor = WorkerCodeDescriptor::new(
        account,
        worker,
        version,
        0,
        "2026-09-08".into(),
        Vec::new(),
        open_compute_storage::worker_repository::EffectiveResourceLimits::standard_defaults(),
        Some((bundle.sha256(), bundle.manifest())),
        None,
        vars,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        CachePolicyDescriptorV1::default(),
        Vec::new(),
    )
    .unwrap();
    let encoded = serde_json::to_value(&descriptor).unwrap();
    assert_eq!(encoded["schemaVersion"], CURRENT_DESCRIPTOR_SCHEMA_VERSION);
    assert_eq!(encoded["compatibilityDate"], "2026-09-08");
    assert_eq!(encoded["compatibilityFlags"], serde_json::json!([]));
    assert!(encoded.get("systemWorkerSourcesSha256").is_none());
    assert!(encoded.get("loaderSchemaVersion").is_none());
    assert_eq!(
        parse_loader_key(&descriptor.loader_key).unwrap(),
        (account, worker, version)
    );
    let first = descriptor.sha256().unwrap();
    let mut changed = descriptor.clone();
    changed.compatibility_date = "2026-09-09".into();
    assert_ne!(first, changed.sha256().unwrap());

    // Legacy v1..=v4 offline digests remain distinct from decoupled v2 and bind source manifest + loader schema.
    let v1_source =
        LegacyDescriptorSource::new(LegacyLoaderFormat::V1PreContainers, "ab".repeat(32)).unwrap();
    let v2_source =
        LegacyDescriptorSource::new(LegacyLoaderFormat::V2Containers, "ab".repeat(32)).unwrap();
    let v3_source =
        LegacyDescriptorSource::new(LegacyLoaderFormat::V3SystemManifest, "ab".repeat(32)).unwrap();
    let v4_source =
        LegacyDescriptorSource::new(LegacyLoaderFormat::V4SystemManifest, "ab".repeat(32)).unwrap();
    let v1_bytes = descriptor.legacy_canonical_bytes(&v1_source).unwrap();
    let v2_bytes = descriptor.legacy_canonical_bytes(&v2_source).unwrap();
    let v3_bytes = descriptor.legacy_canonical_bytes(&v3_source).unwrap();
    let v4_bytes = descriptor.legacy_canonical_bytes(&v4_source).unwrap();
    assert!(
        !String::from_utf8(v1_bytes)
            .unwrap()
            .contains("containerDeclarations")
    );
    assert!(
        String::from_utf8(v2_bytes)
            .unwrap()
            .contains("containerDeclarations")
    );
    assert!(
        String::from_utf8(v3_bytes)
            .unwrap()
            .contains("containerDeclarations")
    );
    assert!(
        String::from_utf8(v4_bytes)
            .unwrap()
            .contains("containerDeclarations")
    );
    let v1_hash = descriptor.legacy_sha256(&v1_source).unwrap();
    let v2_hash = descriptor.legacy_sha256(&v2_source).unwrap();
    let v3_hash = descriptor.legacy_sha256(&v3_source).unwrap();
    let v4_hash = descriptor.legacy_sha256(&v4_source).unwrap();
    assert_ne!(v1_hash, first);
    assert_ne!(v2_hash, first);
    assert_ne!(v3_hash, first);
    assert_ne!(v4_hash, first);
    assert_ne!(v1_hash, v2_hash);
    assert_ne!(v2_hash, v3_hash);
    assert_ne!(v3_hash, v4_hash);
}
