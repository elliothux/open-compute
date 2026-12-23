use super::*;

#[test]
fn p1_offline_snapshot_is_standalone_authenticated_and_rejects_do_symlinks() {
    let (tmp, root) = unique_root();
    let config = storage_config(&root);
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    let scheduler_path = storage.data_dir().ensure_scheduler_db().unwrap();
    drop(
        crate::scheduler::SchedulerStore::open(
            &scheduler_path,
            5_000,
            1,
            storage.identity().instance_id,
        )
        .unwrap(),
    );
    let do_root = storage
        .data_dir()
        .prepare_durable_object_storage(&storage.identity().instance_id.to_string(), "workerd test")
        .unwrap();
    let do_file = do_root.join("state.bin");
    fs::write(&do_file, b"opaque-do-state").unwrap();
    sfs::chmod(&do_file, 0o600).unwrap();
    let outside = tmp.path().join("outside");
    fs::write(&outside, b"outside").unwrap();
    sfs::create_dir_link_for_test(tmp.path(), &do_root.join("forbidden-link"));
    storage
        .bind_object_authority(ObjectStorageKind::Local, &[0xdd; 32])
        .unwrap();
    let artifacts = crate::cloudflare_artifacts::CloudflareArtifactsRepository::new(storage.db());
    let namespace = artifacts
        .ensure_namespace(storage.identity().instance_id, "apps", None, 1)
        .unwrap();
    let repository = artifacts
        .reserve_repository(
            &namespace,
            crate::cloudflare_artifacts::NewArtifactRepository {
                name: "source",
                description: "",
                default_branch: "main",
                read_only: false,
                source: None,
                initial_state: crate::cloudflare_artifacts::ArtifactRepositoryState::Creating,
                now_ms: 1,
            },
        )
        .unwrap();
    artifacts
        .finish_repository_create(repository.id, true, 2)
        .unwrap();
    let git = storage
        .data_dir()
        .artifact_git_dir()
        .join(format!("{}.git", repository.id));
    for relative in ["", "objects", "refs"] {
        let path = git.join(relative);
        fs::create_dir(&path).unwrap();
        sfs::chmod(&path, 0o700).unwrap();
    }
    for (name, bytes) in [
        ("HEAD", b"ref: refs/heads/main\n".as_slice()),
        ("config", b"[core]\n\tbare = true\n".as_slice()),
        ("description", b"snapshot fixture\n".as_slice()),
    ] {
        let path = git.join(name);
        fs::write(&path, bytes).unwrap();
        sfs::chmod(&path, 0o600).unwrap();
    }
    drop(storage);

    let data_dir = DataDir::acquire_existing_offline(&config).unwrap();
    let key = crate::inspect::inspect_master_key(&config).unwrap();
    let snapshot_id = uuid::Uuid::now_v7().hyphenated().to_string();
    let hardening = HardeningConfig::default();
    let mut request = crate::platform_snapshot::PreparePlatformSnapshotRequest {
        snapshot_id: &snapshot_id,
        label: "p1-test",
        created_at_ms: 1,
        release: p1_release_identity(),
        master_key_fingerprint: key.fingerprint(),
        object_backend_kind: ObjectStorageKind::Local,
        object_authority_fingerprint: &"d".repeat(64),
        r2_prefix_fingerprint: &"e".repeat(64),
        config_policy_sha256: &"f".repeat(64),
        object_prefix: &format!(
            "system/snapshots/v1/{}/{snapshot_id}/objects/",
            crate::inspect::inspect_control_db(&data_dir.control_db_path(), 5_000)
                .unwrap()
                .1
                .instance_id
        ),
        hardening: &hardening,
        sqlite_busy_timeout_ms: 5_000,
    };
    let wrong_fingerprint = "0".repeat(64);
    let mut wrong_key_request = request.clone();
    wrong_key_request.master_key_fingerprint = &wrong_fingerprint;
    assert_eq!(
        crate::platform_snapshot::prepare_platform_snapshot(&data_dir, &wrong_key_request)
            .unwrap_err()
            .code(),
        ErrorCode::MasterKeyMismatch
    );

    let mut wrong_schema_request = request.clone();
    wrong_schema_request.release.snapshot_format_version += 1;
    assert_eq!(
        crate::platform_snapshot::prepare_platform_snapshot(&data_dir, &wrong_schema_request)
            .unwrap_err()
            .code(),
        ErrorCode::SnapshotInvalid
    );

    assert_eq!(
        crate::platform_snapshot::prepare_platform_snapshot(&data_dir, &request)
            .unwrap_err()
            .code(),
        ErrorCode::SnapshotInvalid
    );
    let staging = data_dir
        .backup_staging_dir()
        .join(format!("platform-{snapshot_id}"));
    assert!(
        !staging.exists(),
        "staging entries: {:?}",
        fs::read_dir(&staging)
            .map(|entries| entries
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>())
            .ok()
    );
    sfs::remove_dir_link_for_test(&do_root.join("forbidden-link"));
    request.release.snapshot_format_version = 2;
    assert_eq!(
        crate::platform_snapshot::prepare_platform_snapshot(&data_dir, &request)
            .unwrap_err()
            .code(),
        ErrorCode::SnapshotInvalid
    );
    request.release.snapshot_format_version = 1;
    let mut prepared =
        crate::platform_snapshot::prepare_platform_snapshot(&data_dir, &request).unwrap();
    assert!(prepared.manifest.files.iter().any(|file| {
        file.role == open_compute_core::SnapshotFileRole::DurableObjectFile
            && file.restore_path.ends_with("state.bin")
    }));
    assert!(prepared.manifest.files.iter().any(|file| {
        file.role == open_compute_core::SnapshotFileRole::ArtifactGitFile
            && file.restore_path.ends_with("/HEAD")
    }));
    crate::platform_snapshot::sign_snapshot_manifest(&mut prepared.manifest, &key).unwrap();
    crate::platform_snapshot::verify_snapshot_manifest_mac(&prepared.manifest, &key).unwrap();
    prepared.manifest.label.push('x');
    assert_eq!(
        crate::platform_snapshot::verify_snapshot_manifest_mac(&prepared.manifest, &key)
            .unwrap_err()
            .code(),
        ErrorCode::SnapshotInvalid
    );
    prepared.manifest.label.pop();
    reject_artifact_restore_faults(
        &prepared,
        &sfs::canonicalize_local(tmp.path()).unwrap(),
        &git,
        key.fingerprint(),
    );
    let mut malformed_mac = prepared.manifest.clone();
    malformed_mac.manifest_mac = "z".repeat(64);
    assert_eq!(
        crate::platform_snapshot::verify_snapshot_manifest_mac(&malformed_mac, &key)
            .unwrap_err()
            .code(),
        ErrorCode::SnapshotInvalid
    );
    let largest_file = prepared
        .manifest
        .files
        .iter()
        .map(|file| file.size)
        .max()
        .unwrap();
    let total_bytes = prepared.manifest.totals.bytes;
    drop(prepared);

    let control_before = fs::read(data_dir.control_db_path()).unwrap();
    let head_before = fs::read(git.join("HEAD")).unwrap();
    let assert_rejected =
        |request: &crate::platform_snapshot::PreparePlatformSnapshotRequest<'_>, code, message| {
            let error = crate::platform_snapshot::prepare_platform_snapshot(&data_dir, request)
                .unwrap_err();
            assert_eq!(error.code(), code);
            assert_eq!(error.message(), message);
            assert!(!staging.exists());
            assert_eq!(
                fs::read(data_dir.control_db_path()).unwrap(),
                control_before
            );
            assert_eq!(fs::read(&do_file).unwrap(), b"opaque-do-state");
            assert_eq!(fs::read(&outside).unwrap(), b"outside");
        };

    let mut wrong_backend = request.clone();
    wrong_backend.object_backend_kind = ObjectStorageKind::S3;
    let mut wrong_authority = request.clone();
    let foreign_authority = "a".repeat(64);
    wrong_authority.object_authority_fingerprint = &foreign_authority;
    for invalid in [wrong_backend, wrong_authority] {
        assert_rejected(
            &invalid,
            ErrorCode::ObjectStorageAuthorityMismatch,
            "snapshot object authority does not match platform identity",
        );
    }

    let git_root = git.parent().unwrap();
    let moved_git = tmp.path().join("moved.git");
    fs::rename(&git, &moved_git).unwrap();
    assert_rejected(
        &request,
        ErrorCode::SnapshotInvalid,
        "snapshot Artifacts enumeration failed",
    );
    assert!(!git.exists());
    assert_eq!(fs::read(moved_git.join("HEAD")).unwrap(), head_before);
    fs::rename(&moved_git, &git).unwrap();

    let extra_directory = git_root.join("uncatalogued.git");
    fs::create_dir(&extra_directory).unwrap();
    assert_rejected(
        &request,
        ErrorCode::SnapshotInvalid,
        "snapshot Artifacts enumeration failed",
    );
    assert!(extra_directory.is_dir());
    fs::remove_dir(&extra_directory).unwrap();

    let extra_file = git_root.join("unexpected-file");
    let nested_link = git.join("objects/forbidden-link");
    fs::write(&extra_file, b"untouched").unwrap();
    for fault in [&extra_file, &nested_link] {
        if fault == &nested_link {
            sfs::create_dir_link_for_test(tmp.path(), fault);
        }
        assert_rejected(
            &request,
            ErrorCode::SnapshotInvalid,
            "snapshot Artifacts enumeration failed",
        );
        assert!(fs::symlink_metadata(fault).is_ok());
        assert_eq!(fs::read(git.join("HEAD")).unwrap(), head_before);
        if fault == &nested_link {
            sfs::remove_dir_link_for_test(fault);
        } else {
            fs::remove_file(fault).unwrap();
        }
    }

    fs::create_dir(&staging).unwrap();
    let prior_staging = staging.join("existing.bin");
    fs::write(&prior_staging, b"prior staging").unwrap();
    let error =
        crate::platform_snapshot::prepare_platform_snapshot(&data_dir, &request).unwrap_err();
    assert_eq!(error.code(), ErrorCode::SnapshotInvalid);
    assert_eq!(fs::read(&prior_staging).unwrap(), b"prior staging");
    assert_eq!(fs::read_dir(&staging).unwrap().count(), 1);
    assert_eq!(
        fs::read(data_dir.control_db_path()).unwrap(),
        control_before
    );
    fs::remove_file(prior_staging).unwrap();
    fs::remove_dir(&staging).unwrap();

    let count_limited = HardeningConfig {
        max_snapshot_files: 1,
        ..HardeningConfig::default()
    };
    let mut too_many_files = request.clone();
    too_many_files.hardening = &count_limited;
    assert_rejected(
        &too_many_files,
        ErrorCode::SnapshotInvalid,
        "platform snapshot local authority is invalid",
    );

    let file_limited = HardeningConfig {
        max_snapshot_file_bytes: largest_file - 1,
        max_snapshot_total_bytes: total_bytes,
        ..HardeningConfig::default()
    };
    request.hardening = &file_limited;
    assert_eq!(
        crate::platform_snapshot::prepare_platform_snapshot(&data_dir, &request)
            .unwrap_err()
            .code(),
        ErrorCode::SnapshotInvalid
    );
    let staging = data_dir
        .backup_staging_dir()
        .join(format!("platform-{snapshot_id}"));
    assert!(
        !staging.exists(),
        "staging entries: {:?}",
        fs::read_dir(&staging)
            .map(|entries| entries
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>())
            .ok()
    );

    let total_limited = HardeningConfig {
        max_snapshot_file_bytes: largest_file,
        max_snapshot_total_bytes: total_bytes - 1,
        ..HardeningConfig::default()
    };
    request.hardening = &total_limited;
    assert_eq!(
        crate::platform_snapshot::prepare_platform_snapshot(&data_dir, &request)
            .unwrap_err()
            .code(),
        ErrorCode::SnapshotInvalid
    );
}

fn reject_artifact_restore_faults(
    prepared: &crate::platform_snapshot::PreparedPlatformSnapshot,
    parent: &Path,
    git: &Path,
    key_fingerprint: &str,
) {
    use crate::platform_restore::RestoreTarget;
    use open_compute_core::SnapshotFileRole;
    use sha2::{Digest as _, Sha256};

    let dir_identity = |path: &Path| {
        let dir = open_compute_host::open_dir_nofollow(path).unwrap();
        open_compute_host::file_identity(&dir).unwrap()
    };

    let repo = format!(
        "artifacts/git/{}",
        git.file_name().unwrap().to_str().unwrap()
    );
    let source_head = fs::read(git.join("HEAD")).unwrap();
    for fault in [
        "absent-head",
        "corrupt-head",
        "symlink-in-staging",
        "legacy-scheduler",
        "wrong-scheduler-schema",
        "missing-artifact-inventory",
        "missing-description",
        "uncatalogued-repo",
        "unfinished-repo",
        "directory-blocker",
        "published-target-occupied",
        "success",
    ] {
        let target = parent.join(fault);
        fs::create_dir(&target).unwrap();
        let inode = dir_identity(&target);
        let restore = RestoreTarget::acquire(&target).unwrap();
        let staging = restore.staging_root().to_path_buf();
        let mut manifest = prepared.manifest.clone();
        manifest.files.retain(|entry| {
            !(fault == "missing-artifact-inventory"
                && entry.role == SnapshotFileRole::ArtifactGitFile
                || fault == "missing-description"
                    && entry.restore_path == format!("{repo}/description"))
        });
        for entry in &mut manifest.files {
            let original = prepared
                .files
                .iter()
                .find(|file| file.entry.restore_path == entry.restore_path)
                .unwrap();
            if fault == "absent-head" && entry.restore_path == format!("{repo}/HEAD") {
                continue;
            }
            let destination = restore.destination_for(&entry.restore_path).unwrap();
            fs::copy(&original.staging_path, &destination).unwrap();
            if fault == "corrupt-head" && entry.restore_path == format!("{repo}/HEAD") {
                let mut bytes = fs::read(&destination).unwrap();
                bytes[0] ^= 1;
                fs::write(&destination, bytes).unwrap();
            }
            if entry.role == SnapshotFileRole::ControlSqlite {
                let sql = match fault {
                    "uncatalogued-repo" => "DELETE FROM artifact_repositories",
                    "unfinished-repo" => "UPDATE artifact_repositories SET state='deleting'",
                    _ => continue,
                };
                let db = Connection::open(&destination).unwrap();
                assert_eq!(db.execute(sql, []).unwrap(), 1);
                db.close().unwrap();
                let bytes = fs::read(&destination).unwrap();
                entry.size = bytes.len() as u64;
                entry.sha256 = hex::encode(Sha256::digest(bytes));
            }
        }
        if fault == "directory-blocker" {
            let mut entry = manifest
                .files
                .iter()
                .find(|f| f.restore_path == format!("{repo}/HEAD"))
                .unwrap()
                .clone();
            entry.restore_path = format!("{repo}/objects/pack");
            let destination = restore.destination_for(&entry.restore_path).unwrap();
            fs::copy(staging.join(&repo).join("HEAD"), &destination).unwrap();
            manifest.files.push(entry);
        }
        if fault == "symlink-in-staging" {
            sfs::create_dir_link_for_test(git, &staging.join("unexpected-link"));
        }
        let scheduler_before = if matches!(fault, "legacy-scheduler" | "wrong-scheduler-schema") {
            let path = restore.destination_for("scheduler.sqlite").unwrap();
            if fault == "legacy-scheduler" {
                let mut connection = Connection::open(&path).unwrap();
                crate::schema_migrations::migrate_to_for_test(
                    &mut connection,
                    crate::schema_migrations::DatabaseKind::Scheduler,
                    1,
                );
                connection.close().unwrap();
            } else {
                fs::copy(staging.join("control.sqlite"), &path).unwrap();
            }
            sfs::chmod(&path, 0o600).unwrap();
            let bytes = fs::read(path).unwrap();
            manifest.files.push(open_compute_core::SnapshotFileV1 {
                role: SnapshotFileRole::SchedulerSqlite,
                logical_id: "scheduler".into(),
                restore_path: "scheduler.sqlite".into(),
                object_key: "unused".into(),
                size: bytes.len() as u64,
                sha256: hex::encode(Sha256::digest(&bytes)),
                mode: 0o600,
            });
            Some(bytes)
        } else {
            None
        };
        let occupied = target.join("sentinel");
        if fault == "published-target-occupied" {
            fs::write(&occupied, b"late occupant").unwrap();
        }
        let receipt = br#"{"schema_version":1}"#;
        let control_before = fs::read(staging.join("control.sqlite")).unwrap();
        let result = restore.validate_and_publish(&manifest, key_fingerprint, 5_000, receipt);
        assert_eq!(fs::read(git.join("HEAD")).unwrap(), source_head);
        if matches!(fault, "success" | "legacy-scheduler") {
            if let Some(bytes) = scheduler_before {
                assert_eq!(fs::read(target.join("scheduler.sqlite")).unwrap(), bytes);
            }
            assert_eq!(result.unwrap(), target);
            assert!(!staging.exists());
            assert_eq!(
                fs::read(target.join(&repo).join("HEAD")).unwrap(),
                source_head
            );
            for dir in [
                "branches",
                "hooks",
                "info",
                "objects/info",
                "objects/pack",
                "refs/heads",
                "refs/tags",
            ] {
                let dir_path = target.join(&repo).join(dir);
                let metadata = fs::metadata(&dir_path).unwrap();
                assert!(metadata.is_dir(), "{dir}");
                sfs::assert_private_for_test(&dir_path, 0o700);
            }
            assert_eq!(
                fs::read(target.join("operations/last-restore.json")).unwrap(),
                receipt
            );
            continue;
        }

        let error = result.expect_err(fault);
        let (code, message) = match fault {
            "wrong-scheduler-schema" => (
                ErrorCode::MigrationFailed,
                "restore scheduler authority is invalid",
            ),
            "symlink-in-staging" => (
                ErrorCode::RestoreInvalid,
                "restore staged file inventory is invalid",
            ),
            "absent-head" => (
                ErrorCode::RestoreInvalid,
                "restore staged file inventory does not match the authenticated manifest",
            ),
            "corrupt-head" => (
                ErrorCode::RestoreInvalid,
                "restore staged file bytes do not match the authenticated manifest",
            ),
            "directory-blocker" => (ErrorCode::PathInvalid, "owned path must be a directory"),
            "published-target-occupied" => (
                ErrorCode::RestoreInvalid,
                "fresh-host restore failed validation",
            ),
            _ => (
                ErrorCode::RestoreInvalid,
                "restore Artifacts catalog is invalid",
            ),
        };
        assert_eq!(error.code(), code, "{fault}: {error:?}");
        assert_eq!(error.message(), message, "{fault}");
        assert_eq!(dir_identity(&target), inode, "{fault}");
        if fault == "published-target-occupied" {
            assert_eq!(fs::read(&occupied).unwrap(), b"late occupant");
            assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
        } else {
            assert_eq!(fs::read_dir(&target).unwrap().count(), 0, "{fault}");
            assert!(!staging.join("operations").exists(), "{fault}");
            assert_eq!(
                fs::read(staging.join("control.sqlite")).unwrap(),
                control_before,
                "{fault}"
            );
        }
        if let Some(bytes) = scheduler_before {
            assert_eq!(fs::read(staging.join("scheduler.sqlite")).unwrap(), bytes);
        }
        if fault == "directory-blocker" {
            assert_eq!(
                fs::read(staging.join(&repo).join("objects/pack")).unwrap(),
                source_head
            );
        }
    }
}
