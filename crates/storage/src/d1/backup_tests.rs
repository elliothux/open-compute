use super::*;
use open_compute_core::{InstanceId, ResourceId};

#[test]
fn online_backup_rejects_existing_destination_and_leaves_no_sidecars() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source.sqlite");
    let account = InstanceId::generate();
    let resource = ResourceId::generate();
    let engine = D1Engine::create(&source, account, resource, 10, 256 * 1024 * 1024).unwrap();
    let existing = temp.path().join("existing.sqlite");
    std::fs::write(&existing, b"occupied").unwrap();
    assert_eq!(
        engine.online_backup(&existing).unwrap_err().code(),
        ErrorCode::D1InternalProtocolError
    );

    let snapshot = temp.path().join("snapshot.sqlite");
    engine.online_backup(&snapshot).unwrap();
    assert!(snapshot.is_file());
    for suffix in ["-wal", "-shm"] {
        assert!(
            !temp
                .path()
                .join(format!("snapshot.sqlite{suffix}"))
                .exists()
        );
    }
}
