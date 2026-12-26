use super::*;
use crate::PlatformStorage;
use crate::worker_repository::{
    EffectiveResourceLimits, NewVersion, NewVersionProducts, VersionContentKind, WorkerRepository,
};
use open_compute_core::clock::SystemClock;
use open_compute_core::config::DataConfig;
use open_compute_core::{CanonicalPermissions, RequestId};
use std::collections::BTreeMap;

fn open_storage() -> (tempfile::TempDir, PlatformStorage) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let storage = PlatformStorage::bootstrap(
        &DataConfig {
            path: root.clone(),
            master_key_file: root.join("keys/master.key"),
            master_key_env: None,
            sqlite_busy_timeout_ms: 5_000,
            free_space_soft_bytes: 1_073_741_824,
            free_space_hard_bytes: 268_435_456,
        },
        &SystemClock,
    )
    .unwrap();
    (temp, storage)
}

fn new_repo_request(
    name: &str,
    initial_state: ArtifactRepositoryState,
    read_only: bool,
    now_ms: i64,
) -> NewArtifactRepository<'_> {
    NewArtifactRepository {
        name,
        description: "desc",
        default_branch: "main",
        read_only,
        source: None,
        initial_state,
        now_ms,
    }
}

#[test]
fn namespace_guard_errors_fail_closed() {
    let (_temp, storage) = open_storage();
    let instance = storage.identity().instance_id;
    let catalog = CloudflareArtifactsRepository::new(storage.db());
    assert_eq!(
        catalog
            .namespace_by_name(instance, "missing")
            .unwrap_err()
            .code(),
        ErrorCode::ResourceNotFound
    );
    assert_eq!(
        catalog
            .namespace(instance, ResourceId::generate())
            .unwrap_err()
            .code(),
        ErrorCode::ResourceNotFound
    );
    storage
        .db()
        .with_immediate(|tx| {
            tx.execute(
                "INSERT INTO artifact_namespaces
                 (id, name, jurisdiction, max_repositories,
                  max_tokens_per_repository, created_at_ms, updated_at_ms)
                 VALUES (?1, 'eu-apps', 'eu', 10, 4, 1, 1)",
                params![ResourceId::generate()],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    assert_eq!(
        catalog
            .ensure_namespace(instance, "eu-apps", None, 2)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceNameConflict
    );
}

#[test]
fn repository_guard_errors_fail_closed() {
    let (_temp, storage) = open_storage();
    let instance = storage.identity().instance_id;
    let catalog = CloudflareArtifactsRepository::new(storage.db());
    let namespace = catalog.ensure_namespace(instance, "apps", None, 3).unwrap();
    assert_eq!(
        catalog
            .reserve_repository(
                &namespace,
                new_repo_request("bad", ArtifactRepositoryState::Ready, false, 4),
            )
            .unwrap_err()
            .code(),
        ErrorCode::ResourceInvariantViolation
    );
    let importing = catalog
        .reserve_repository(
            &namespace,
            new_repo_request("imported", ArtifactRepositoryState::Importing, false, 5),
        )
        .unwrap();
    assert_eq!(
        catalog
            .finish_repository_import(importing.id, "../bad", 6)
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );
    let imported = catalog
        .finish_repository_import(importing.id, "trunk", 7)
        .unwrap();
    assert_eq!(imported.state, ArtifactRepositoryState::Ready);
    assert_eq!(imported.default_branch, "trunk");
    assert_eq!(
        catalog
            .finish_repository_import(imported.id, "main", 8)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceInvariantViolation
    );
    let mut capped = namespace.clone();
    capped.max_repositories = 1;
    let err = catalog
        .reserve_repository(
            &capped,
            new_repo_request("second", ArtifactRepositoryState::Creating, false, 9),
        )
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::QuotaExceeded);
    assert_eq!(
        catalog
            .finish_delete_repository(imported.id, 10)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceInvariantViolation
    );
    assert_eq!(
        catalog
            .cancel_delete_repository(imported.id, 11)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceInvariantViolation
    );
    let ro = catalog
        .reserve_repository(
            &namespace,
            new_repo_request("readonly", ArtifactRepositoryState::Creating, true, 12),
        )
        .unwrap();
    let ro_ready = catalog.finish_repository_create(ro.id, true, 13).unwrap();
    assert_eq!(
        catalog.record_push(ro_ready.id, 14).unwrap_err().code(),
        ErrorCode::ResourceInvariantViolation
    );
    let err = storage
        .db()
        .with_read(|conn| read_repository(conn, ArtifactRepoId::generate()))
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ResourceNotFound);
}

#[test]
fn token_guard_errors_fail_closed() {
    let (_temp, storage) = open_storage();
    let instance = storage.identity().instance_id;
    let catalog = CloudflareArtifactsRepository::new(storage.db());
    let namespace = catalog.ensure_namespace(instance, "apps", None, 1).unwrap();
    let repo = catalog
        .reserve_repository(
            &namespace,
            new_repo_request("repo", ArtifactRepositoryState::Creating, false, 2),
        )
        .unwrap();
    let ready = catalog.finish_repository_create(repo.id, true, 3).unwrap();
    let digest = [1_u8; 32];
    for (expires_at_ms, max_tokens) in [(10, 2), (100, 0)] {
        let req = NewArtifactToken {
            id: ArtifactTokenId::generate(),
            digest: &digest,
            scope: ArtifactTokenScope::Read,
            expires_at_ms,
            now_ms: 10,
            max_tokens,
        };
        assert_eq!(
            catalog.create_token(&ready, req).unwrap_err().code(),
            ErrorCode::LimitInvalid
        );
    }
    let first = NewArtifactToken {
        id: ArtifactTokenId::generate(),
        digest: &digest,
        scope: ArtifactTokenScope::Read,
        expires_at_ms: 100,
        now_ms: 10,
        max_tokens: 1,
    };
    catalog.create_token(&ready, first).unwrap();
    let second = NewArtifactToken {
        id: ArtifactTokenId::generate(),
        digest: &[2_u8; 32],
        scope: ArtifactTokenScope::Write,
        expires_at_ms: 100,
        now_ms: 10,
        max_tokens: 1,
    };
    assert_eq!(
        catalog.create_token(&ready, second).unwrap_err().code(),
        ErrorCode::QuotaExceeded
    );
    assert_eq!(
        catalog
            .revoke_namespace_token(namespace.id, ArtifactTokenId::generate(), 20)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceNotFound
    );
}

#[test]
fn binding_guard_and_corrupt_permissions_fail_closed() {
    let (_temp, storage) = open_storage();
    let instance = storage.identity().instance_id;
    let catalog = CloudflareArtifactsRepository::new(storage.db());
    let namespace = catalog.ensure_namespace(instance, "apps", None, 1).unwrap();
    let workers = WorkerRepository::new(storage.db());
    let request = RequestId::generate();
    let (worker, _) = workers
        .create_worker(instance, "artifact-check", request, 30, 1_000_000)
        .unwrap();
    let version = VersionId::generate();
    let binding = NewVersionArtifactBinding {
        id: BindingId::generate(),
        name: "ARTIFACTS".into(),
        namespace_id: namespace.id,
        namespace_generation: 1,
        capability_version: 1,
        permissions: CanonicalPermissions::default(),
        descriptor_sha256: [9_u8; 32],
    };
    workers
        .insert_staging_version(
            &NewVersion {
                id: version,
                instance_id: instance,
                worker_id: worker.id,
                content_kind: VersionContentKind::Worker,
                artifact_sha256: Some([8_u8; 32]),
                artifact_size: Some(100),
                artifact_schema_version: Some(1),
                main_module: Some("index.js".into()),
                worker_code_sha256: [7_u8; 32],
                compatibility_date: "2026-09-08".into(),
                compatibility_flags: Vec::new(),
                resource_limits: EffectiveResourceLimits::standard_defaults(),
                vars: BTreeMap::new(),
                secrets: BTreeMap::new(),
                request_id: request,
                now_ms: 31,
            },
            &NewVersionProducts {
                artifact_bindings: std::slice::from_ref(&binding),
                ..NewVersionProducts::default()
            },
            1_000_000,
        )
        .unwrap();
    workers.begin_validation(version).unwrap();
    workers.mark_ready(version, 32).unwrap();
    assert_eq!(
        catalog
            .authorize_binding(binding.id, version, &[0_u8; 32])
            .unwrap_err()
            .code(),
        ErrorCode::ResourceInvariantViolation
    );
    storage
        .db()
        .with_immediate(|tx| {
            let err = insert_version_bindings(tx, version, std::slice::from_ref(&binding), 33)
                .unwrap_err();
            assert_eq!(err.code(), ErrorCode::ResourceInvariantViolation);
            tx.execute(
                "UPDATE version_artifact_bindings SET permissions_json = X'78' WHERE id = ?1",
                params![binding.id],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    assert_eq!(
        catalog.version_bindings(version).unwrap_err().code(),
        ErrorCode::ResourceInvariantViolation
    );
}

#[test]
fn trigger_failures_map_to_catalog_errors() {
    let (_temp, storage) = open_storage();
    let instance = storage.identity().instance_id;
    let catalog = CloudflareArtifactsRepository::new(storage.db());
    let namespace = catalog.ensure_namespace(instance, "ok", None, 1).unwrap();
    let repo = catalog
        .reserve_repository(
            &namespace,
            new_repo_request("ok-repo", ArtifactRepositoryState::Creating, false, 2),
        )
        .unwrap();
    let ready = catalog.finish_repository_create(repo.id, true, 3).unwrap();
    let deleting_repo = catalog
        .reserve_repository(
            &namespace,
            new_repo_request("deleting", ArtifactRepositoryState::Creating, false, 4),
        )
        .unwrap();
    let deleting_ready = catalog
        .finish_repository_create(deleting_repo.id, true, 5)
        .unwrap();
    let deleting = catalog
        .begin_delete_repository(deleting_ready.id, 6)
        .unwrap();
    storage
        .db()
        .with_immediate(|tx| {
            tx.execute_batch(
                "CREATE TRIGGER fail_ns_ins BEFORE INSERT ON artifact_namespaces
                 BEGIN SELECT RAISE(ABORT, 'blocked'); END;
                 CREATE TRIGGER fail_repo_ins BEFORE INSERT ON artifact_repositories
                 BEGIN SELECT RAISE(ABORT, 'blocked'); END;
                 CREATE TRIGGER fail_repo_upd BEFORE UPDATE ON artifact_repositories
                 BEGIN SELECT RAISE(ABORT, 'blocked'); END;
                 CREATE TRIGGER fail_tok_ins BEFORE INSERT ON artifact_repo_tokens
                 BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    let tok = NewArtifactToken {
        id: ArtifactTokenId::generate(),
        digest: &[3_u8; 32],
        scope: ArtifactTokenScope::Read,
        expires_at_ms: 100,
        now_ms: 9,
        max_tokens: 2,
    };
    let codes = [
        catalog
            .ensure_namespace(instance, "blocked", None, 4)
            .unwrap_err()
            .code(),
        catalog
            .reserve_repository(
                &namespace,
                new_repo_request("blocked", ArtifactRepositoryState::Creating, false, 5),
            )
            .unwrap_err()
            .code(),
        catalog
            .finish_delete_repository(deleting.id, 6)
            .unwrap_err()
            .code(),
        catalog
            .cancel_delete_repository(deleting.id, 7)
            .unwrap_err()
            .code(),
        catalog.record_push(ready.id, 8).unwrap_err().code(),
        catalog.create_token(&ready, tok).unwrap_err().code(),
    ];
    for code in codes {
        assert_eq!(code, ErrorCode::MigrationFailed);
    }
}

#[test]
fn missing_tables_map_to_catalog_errors() {
    let (_temp, storage) = open_storage();
    let instance = storage.identity().instance_id;
    let catalog = CloudflareArtifactsRepository::new(storage.db());
    let namespace = catalog.ensure_namespace(instance, "ok", None, 1).unwrap();
    let repo = catalog
        .reserve_repository(
            &namespace,
            new_repo_request("ok-repo", ArtifactRepositoryState::Creating, false, 2),
        )
        .unwrap();
    let ready = catalog.finish_repository_create(repo.id, true, 3).unwrap();
    storage
        .db()
        .with_immediate(|tx| {
            tx.execute_batch(
                "DROP TABLE version_artifact_bindings;
                 DROP TABLE artifact_repo_tokens;
                 DROP TABLE artifact_repositories;
                 DROP TABLE artifact_namespaces;",
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    assert_missing_table_errors(storage.db(), catalog, instance, &namespace, &ready);
}

fn assert_missing_table_errors(
    db: &ControlDb,
    catalog: CloudflareArtifactsRepository<'_>,
    instance: InstanceId,
    namespace: &ArtifactNamespaceRecord,
    ready: &ArtifactRepositoryRecord,
) {
    let tok = NewArtifactToken {
        id: ArtifactTokenId::generate(),
        digest: &[4_u8; 32],
        scope: ArtifactTokenScope::Read,
        expires_at_ms: 100,
        now_ms: 14,
        max_tokens: 2,
    };
    let codes = [
        catalog.list_namespaces(instance).unwrap_err().code(),
        catalog
            .namespace_by_name(instance, "ok")
            .unwrap_err()
            .code(),
        catalog
            .namespace(instance, namespace.id)
            .unwrap_err()
            .code(),
        catalog
            .reserve_repository(
                namespace,
                new_repo_request("x", ArtifactRepositoryState::Creating, false, 10),
            )
            .unwrap_err()
            .code(),
        catalog
            .finish_repository_import(ready.id, "main", 11)
            .unwrap_err()
            .code(),
        catalog
            .repository_by_name(instance, "ok", "ok-repo")
            .unwrap_err()
            .code(),
        catalog.list_repositories(namespace.id).unwrap_err().code(),
        catalog.list_live_repositories().unwrap_err().code(),
        catalog
            .begin_delete_repository(ready.id, 12)
            .unwrap_err()
            .code(),
        catalog
            .finish_delete_repository(ready.id, 13)
            .unwrap_err()
            .code(),
        catalog.create_token(ready, tok).unwrap_err().code(),
        catalog
            .revoke_token(ready.id, ArtifactTokenId::generate(), 15)
            .unwrap_err()
            .code(),
        catalog
            .revoke_namespace_token(namespace.id, ArtifactTokenId::generate(), 16)
            .unwrap_err()
            .code(),
        catalog
            .authenticate_token(ready.id, &[4_u8; 32], false, 17)
            .unwrap_err()
            .code(),
        catalog
            .authorize_binding(BindingId::generate(), VersionId::generate(), &[0_u8; 32])
            .unwrap_err()
            .code(),
        db.with_read(|conn| read_repository(conn, ready.id))
            .unwrap_err()
            .code(),
        db.with_read(|conn| read_token(conn, ArtifactTokenId::generate()))
            .unwrap_err()
            .code(),
    ];
    for code in codes {
        assert_eq!(code, ErrorCode::MigrationFailed);
    }
}
