use super::*;

#[test]
fn durable_object_storage_marker_is_stable_and_inspectable() {
    let (_tmp, root) = unique_root();
    let config = storage_config(&root);
    let owned = DataDir::acquire(&config).unwrap();
    let path = owned
        .prepare_durable_object_storage("platform-id", "workerd-version")
        .unwrap();
    assert_eq!(
        inspect_durable_object_storage(&root, "platform-id", "workerd-version").unwrap(),
        path
    );
    assert_eq!(
        inspect_durable_object_storage(&root, "other-platform", "workerd-version")
            .unwrap_err()
            .code(),
        ErrorCode::DoStorageUnavailable
    );
    assert_eq!(
        owned
            .prepare_durable_object_storage("platform-id", "other-workerd")
            .unwrap_err()
            .code(),
        ErrorCode::DoStorageUnavailable
    );
}

#[test]
fn r27_accepts_the_previous_release_marker_without_rewriting_it() {
    let (_tmp, root) = unique_root();
    let owned = DataDir::acquire(&storage_config(&root)).unwrap();
    let previous = "workerd 2026-09-30";
    let current = "workerd 2026-12-01";
    let path = owned
        .prepare_durable_object_storage("platform-id", previous)
        .unwrap();
    let marker = root.join("do/format.json");
    let original = fs::read(&marker).unwrap();
    assert_eq!(
        inspect_durable_object_storage(&root, "platform-id", current).unwrap(),
        path
    );
    assert_eq!(
        owned
            .prepare_durable_object_storage("platform-id", current)
            .unwrap(),
        path
    );
    assert_eq!(fs::read(marker).unwrap(), original);
    assert!(inspect_durable_object_storage(&root, "other-instance", current).is_err());

    let (_other_tmp, other_root) = unique_root();
    let other = DataDir::acquire(&storage_config(&other_root)).unwrap();
    other
        .prepare_durable_object_storage("platform-id", current)
        .unwrap();
    assert!(inspect_durable_object_storage(&other_root, "platform-id", previous).is_err());
}
