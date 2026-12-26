use super::*;
use open_compute_core::clock::SystemClock;
use open_compute_core::config::DataConfig;
use open_compute_storage::PlatformStorage;

fn storage(temp: &tempfile::TempDir) -> Arc<PlatformStorage> {
    let root = temp.path().join("data");
    Arc::new(
        PlatformStorage::bootstrap(
            &DataConfig {
                path: root.clone(),
                master_key_file: root.join("keys/master.key"),
                master_key_env: None,
                sqlite_busy_timeout_ms: 5_000,
                free_space_soft_bytes: 1,
                free_space_hard_bytes: 1,
            },
            &SystemClock,
        )
        .unwrap(),
    )
}

#[test]
fn repository_token_syntax_requires_lowercase_hex() {
    assert!(token_secret("art_v1_0123456789abcdef0123456789abcdef01234567").is_ok());
    assert!(token_secret("art_v1_0123456789ABCDEF0123456789abcdef01234567").is_err());
}

#[test]
fn startup_reconciles_incomplete_create_and_delete_states() {
    let temp = tempfile::tempdir().unwrap();
    let storage = storage(&temp);
    let account = storage.identity().instance_id;
    let catalog = CloudflareArtifactsRepository::new(storage.db());
    let namespace = catalog.ensure_namespace(account, "apps", None, 1).unwrap();
    let complete = catalog
        .reserve_repository(
            &namespace,
            NewArtifactRepository {
                name: "complete",
                description: "",
                default_branch: "main",
                read_only: false,
                source: None,
                initial_state: ArtifactRepositoryState::Creating,
                now_ms: 2,
            },
        )
        .unwrap();
    let missing = catalog
        .reserve_repository(
            &namespace,
            NewArtifactRepository {
                name: "missing",
                description: "",
                default_branch: "main",
                read_only: false,
                source: None,
                initial_state: ArtifactRepositoryState::Creating,
                now_ms: 3,
            },
        )
        .unwrap();
    let deleting = catalog
        .reserve_repository(
            &namespace,
            NewArtifactRepository {
                name: "deleting",
                description: "",
                default_branch: "main",
                read_only: false,
                source: None,
                initial_state: ArtifactRepositoryState::Creating,
                now_ms: 4,
            },
        )
        .unwrap();
    let git = GitRepositoryStore::open(
        storage.data_dir().artifact_git_dir(),
        storage.data_dir().artifact_quarantine_dir(),
        1024 * 1024,
    )
    .unwrap();
    git.initialize(complete.id, "main").unwrap();
    git.initialize(deleting.id, "main").unwrap();
    catalog
        .finish_repository_create(deleting.id, true, 5)
        .unwrap();
    catalog.begin_delete_repository(deleting.id, 6).unwrap();

    ArtifactApiState::new(
        Arc::clone(&storage),
        ArtifactsConfig::default(),
        Arc::new(Semaphore::new(16)),
    )
    .unwrap();

    let records = catalog.list_live_repositories().unwrap();
    assert_eq!(
        records
            .iter()
            .find(|record| record.id == complete.id)
            .unwrap()
            .state,
        ArtifactRepositoryState::Ready
    );
    assert_eq!(
        records
            .iter()
            .find(|record| record.id == missing.id)
            .unwrap()
            .state,
        ArtifactRepositoryState::Failed
    );
    assert!(!records.iter().any(|record| record.id == deleting.id));
    assert!(!git.path(deleting.id).exists());
}

#[tokio::test]
async fn api_admission_tokens_fork_and_lease_drain_are_fenced() {
    let temp = tempfile::tempdir().unwrap();
    let storage = storage(&temp);
    let account = storage.identity().instance_id;
    let config = ArtifactsConfig {
        public_origin: "https://artifacts.example.test".to_owned(),
        lease_drain_timeout_ms: 1,
        ..ArtifactsConfig::default()
    };
    let requests = Arc::new(Semaphore::new(1));
    let api = ArtifactApiState::new(storage, config, Arc::clone(&requests)).unwrap();
    let other_temp = tempfile::tempdir().unwrap();
    let other = ArtifactApiState::new(
        self::storage(&other_temp),
        ArtifactsConfig::default(),
        requests,
    )
    .unwrap();
    assert_eq!(api.max_request_bytes(), 256 * 1024 * 1024);
    let permit = api.admit_git().unwrap();
    assert_eq!(
        other.admit_git().unwrap_err().code(),
        ErrorCode::AdmissionBusy
    );
    drop(permit);
    drop(other.admit_git().unwrap());

    api.create_namespace(account, "apps", 1).unwrap();
    let source = api
        .create_repository(
            account,
            "apps",
            CreateRepositoryRequest {
                name: "source",
                description: "source repo",
                default_branch: "main",
                read_only: false,
            },
            2,
        )
        .unwrap();
    assert_eq!(
        api.repository_for_binding(account, "apps", "source")
            .unwrap()
            .id,
        source.id
    );
    assert_eq!(api.list_namespaces(account).unwrap().len(), 1);
    assert_eq!(api.list_repositories(account, "apps").unwrap().len(), 1);
    assert_eq!(
        api.remote("apps", "source"),
        format!("https://artifacts.example.test/git/{account}/apps/source.git")
    );
    assert_eq!(api.object_count(source.id).unwrap(), 0);
    drop(api.admit_git_mutation(source.id).unwrap());

    assert_eq!(
        api.issue_token(
            account,
            "apps",
            "source",
            ArtifactTokenScope::Read,
            Some(59),
            3,
        )
        .unwrap_err()
        .code(),
        ErrorCode::LimitInvalid
    );
    let token = api
        .issue_token(
            account,
            "apps",
            "source",
            ArtifactTokenScope::Read,
            Some(60),
            3,
        )
        .unwrap();
    assert_eq!(
        api.authenticate_git(&source, &token.plaintext, false, 4)
            .unwrap(),
        token.record.id
    );
    assert_eq!(
        api.authenticate_git(&source, &token.plaintext, true, 4)
            .unwrap_err()
            .code(),
        ErrorCode::BindingPermissionDenied
    );
    assert!(
        api.revoke_token_value(account, "apps", "source", &token.record.id.to_string(), 5,)
            .unwrap()
    );
    assert!(
        !api.revoke_token_value(account, "apps", "source", &token.record.id.to_string(), 6,)
            .unwrap()
    );
    assert_eq!(api.list_tokens(account, "apps", "source").unwrap().len(), 1);

    let fork = api
        .fork_repository(
            account,
            "apps",
            ForkRepositoryRequest {
                source_name: "source",
                target_name: "fork",
                description: None,
                read_only: Some(true),
                default_branch_only: false,
            },
            7,
        )
        .unwrap();
    assert!(fork.read_only);
    assert_eq!(api.object_count(fork.id).unwrap(), 0);

    assert_eq!(
        api.read_object(account, "apps", "source", "bad")
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );
    assert_eq!(
        api.commit_log(account, "apps", "source", None, 0, 0)
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );
    assert_eq!(
        api.import_repository(ImportRepositoryRequest {
            instance_id: account,
            namespace: "apps".to_owned(),
            name: "unsafe".to_owned(),
            remote: "http://127.0.0.1/repo.git".to_owned(),
            branch: None,
            depth: None,
            description: String::new(),
            read_only: false,
            now_ms: 8,
        })
        .await
        .unwrap_err()
        .code(),
        ErrorCode::PathInvalid
    );

    let (_, lease) = api
        .repository_with_lease(account, "apps", "source")
        .unwrap();
    assert_eq!(
        api.delete_repository(account, "apps", "source", 9)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceUnavailable
    );
    drop(lease);
    api.delete_repository(account, "apps", "source", 10)
        .unwrap();
    api.delete_repository(account, "apps", "fork", 11).unwrap();
}

#[test]
fn startup_reconciles_corrupt_ready_importing_forking_and_failed_repositories() {
    let temp = tempfile::tempdir().unwrap();
    let storage = storage(&temp);
    let account = storage.identity().instance_id;
    let catalog = CloudflareArtifactsRepository::new(storage.db());
    let namespace = catalog.ensure_namespace(account, "apps", None, 1).unwrap();
    let reserve = |name: &str, initial_state: ArtifactRepositoryState, now_ms: i64| {
        catalog
            .reserve_repository(
                &namespace,
                NewArtifactRepository {
                    name,
                    description: "",
                    default_branch: "main",
                    read_only: false,
                    source: None,
                    initial_state,
                    now_ms,
                },
            )
            .unwrap()
    };

    let ready_corrupt = reserve("ready-corrupt", ArtifactRepositoryState::Creating, 2);
    catalog
        .finish_repository_create(ready_corrupt.id, true, 3)
        .unwrap();
    let importing_ok = reserve("importing-ok", ArtifactRepositoryState::Importing, 4);
    let importing_corrupt = reserve("importing-corrupt", ArtifactRepositoryState::Importing, 5);
    let forking_ok = reserve("forking-ok", ArtifactRepositoryState::Forking, 6);
    let forking_corrupt = reserve("forking-corrupt", ArtifactRepositoryState::Forking, 7);
    let failed_corrupt = reserve("failed-corrupt", ArtifactRepositoryState::Creating, 8);
    catalog
        .fail_repository(failed_corrupt.id, ArtifactRepositoryState::Creating, 9)
        .unwrap();

    let git = GitRepositoryStore::open(
        storage.data_dir().artifact_git_dir(),
        storage.data_dir().artifact_quarantine_dir(),
        1024 * 1024,
    )
    .unwrap();
    git.initialize(importing_ok.id, "main").unwrap();
    git.initialize(forking_ok.id, "main").unwrap();

    ArtifactApiState::new(
        Arc::clone(&storage),
        ArtifactsConfig::default(),
        Arc::new(Semaphore::new(16)),
    )
    .unwrap();

    let records = catalog.list_live_repositories().unwrap();
    let state_of =
        |id: ArtifactRepoId| records.iter().find(|record| record.id == id).unwrap().state;
    assert_eq!(state_of(ready_corrupt.id), ArtifactRepositoryState::Failed);
    assert_eq!(state_of(importing_ok.id), ArtifactRepositoryState::Ready);
    assert_eq!(
        state_of(importing_corrupt.id),
        ArtifactRepositoryState::Failed
    );
    assert_eq!(state_of(forking_ok.id), ArtifactRepositoryState::Ready);
    assert_eq!(
        state_of(forking_corrupt.id),
        ArtifactRepositoryState::Failed
    );
    assert_eq!(state_of(failed_corrupt.id), ArtifactRepositoryState::Failed);
}

#[tokio::test]
async fn import_abandon_token_expiry_and_plaintext_revoke_cover_error_paths() {
    let temp = tempfile::tempdir().unwrap();
    let storage = storage(&temp);
    let account = storage.identity().instance_id;
    let api = ArtifactApiState::new(
        storage,
        ArtifactsConfig::default(),
        Arc::new(Semaphore::new(4)),
    )
    .unwrap();
    api.create_namespace(account, "apps", 1).unwrap();
    let repo = api
        .create_repository(
            account,
            "apps",
            CreateRepositoryRequest {
                name: "demo",
                description: "",
                default_branch: "main",
                read_only: false,
            },
            2,
        )
        .unwrap();

    // Non-numeric ?expires= rejected by token_secret.
    assert!(
        token_secret("art_v1_0123456789abcdef0123456789abcdef01234567?expires=not-a-number")
            .is_err()
    );
    assert_eq!(
        require_ready(&ArtifactRepositoryRecord {
            state: ArtifactRepositoryState::Creating,
            ..repo.clone()
        })
        .unwrap_err()
        .code(),
        ErrorCode::ResourceNotReady
    );
    assert_eq!(invariant().code(), ErrorCode::ResourceInvariantViolation);

    // Overflowing expiry rejected before token issuance.
    assert_eq!(
        api.issue_token(
            account,
            "apps",
            "demo",
            ArtifactTokenScope::Read,
            Some(60),
            i64::MAX,
        )
        .unwrap_err()
        .code(),
        ErrorCode::LimitInvalid
    );

    // Revoke by plaintext token exercises authenticate_git path.
    let issued = api.issue_initial_token(account, "apps", "demo", 3).unwrap();
    assert!(
        api.revoke_token_value(account, "apps", "demo", &issued.plaintext, 4)
            .unwrap()
    );

    // Missing namespace fails import_repository_blocking before any network request.
    assert_eq!(
        api.import_repository(ImportRepositoryRequest {
            instance_id: account,
            namespace: "missing".to_owned(),
            name: "repo".to_owned(),
            remote: "https://example.com/org/repo.git".to_owned(),
            branch: None,
            depth: None,
            description: String::new(),
            read_only: false,
            now_ms: 5,
        })
        .await
        .unwrap_err()
        .code(),
        ErrorCode::ResourceNotFound
    );

    // abandon_created_repository returns cause when delete succeeds, cleanup error otherwise.
    let cause = PlatformError::new(ErrorCode::LimitInvalid, "initial failure");
    assert_eq!(
        api.abandon_created_repository(account, "apps", "demo", 6, cause)
            .code(),
        ErrorCode::LimitInvalid
    );
    let second_cause = PlatformError::new(ErrorCode::LimitInvalid, "second");
    assert_eq!(
        api.abandon_created_repository(account, "apps", "demo", 7, second_cause)
            .code(),
        ErrorCode::ResourceNotFound
    );
}
