use super::*;

#[test]
fn partially_created_key_is_rejected() {
    let (_tmp, root) = unique_root();
    let config = storage_config(&root);
    let _ = DataDir::acquire(&config).unwrap();
    drop(
        open_compute_host::open_regular_nofollow(&config.master_key_file, true, true, true)
            .unwrap(),
    );
    let err = master_key::resolve(&config).expect_err("empty key");
    assert_eq!(err.code(), ErrorCode::MasterKeyMismatch);
}
