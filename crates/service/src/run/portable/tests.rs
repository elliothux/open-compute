use super::config::{render_portable_config_toml, validate_portable_config};
use super::root::{
    EphemeralRunGuard, INIT_STAGING_FILE, PORTABLE_METADATA_FILE, PORTABLE_SCHEMA_VERSION,
    PortableMetadata, PortablePhase, RootState, clean_root_atomic_temps,
    cleanup_ephemeral_run_files, ensure_root_exists_private, inspect_root_contents, preflight_root,
    prepare_locked_root, validate_listen,
};
use super::{PortableArgs, run_portable_with_shutdown};
use crate::cli::{Command, execute, parse_from};
use crate::config_load::load_platform_config_from;
use open_compute_core::{ErrorCode, InstanceId};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::process::ExitCode;
use tokio::sync::watch;

fn short_tempdir() -> tempfile::TempDir {
    #[cfg(unix)]
    {
        tempfile::Builder::new()
            .prefix("ocp-")
            .tempdir_in("/tmp")
            .unwrap()
    }
    #[cfg(windows)]
    {
        tempfile::tempdir().unwrap()
    }
}

#[test]
fn validate_listen_accepts_only_exact_loopback_literals() {
    let v4 = validate_listen("127.0.0.1:0").unwrap();
    assert_eq!(v4.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_eq!(v4.port(), 0);
    let v6 = validate_listen("[::1]:8788").unwrap();
    assert_eq!(v6.ip(), IpAddr::V6(Ipv6Addr::LOCALHOST));
    assert_eq!(v6.port(), 8788);

    for bad in [
        "0.0.0.0:8788",
        "[::]:8788",
        "localhost:8788",
        "127.0.0.2:8788",
        "192.168.1.10:8788",
        "127.0.0.1",
        "example.com:8788",
    ] {
        assert_eq!(
            validate_listen(bad).unwrap_err().code(),
            ErrorCode::ConfigInvalid,
            "expected rejection for {bad}"
        );
    }
}

#[test]
fn cli_rejects_managed_flags_and_aliases() {
    let parsed = parse_from([
        "ocd",
        "portable",
        "--data-dir",
        if cfg!(windows) {
            r"C:\tmp\portable-test"
        } else {
            "/tmp/portable-test"
        },
    ])
    .unwrap();
    assert!(matches!(parsed.command, Command::Portable { .. }));

    for forbidden in ["--system", "--instance", "--config"] {
        let mut args = vec![
            "ocd",
            "portable",
            "--data-dir",
            if cfg!(windows) {
                r"C:\tmp\portable-test"
            } else {
                "/tmp/portable-test"
            },
            forbidden,
        ];
        if forbidden != "--system" {
            args.push("value");
        }
        assert!(
            parse_from(args).is_err(),
            "expected rejection for {forbidden}"
        );
    }
    assert!(parse_from(["ocd", "standalone"]).is_err());
}

#[tokio::test]
async fn execute_rejects_system_flag_early_without_touching_globals() {
    let mut cli = parse_from([
        "ocd",
        "portable",
        "--data-dir",
        if cfg!(windows) {
            r"C:\tmp\portable-test"
        } else {
            "/tmp/portable-test"
        },
    ])
    .unwrap();
    cli.system = true;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = execute(cli, &mut stdout, &mut stderr).await;
    assert_ne!(code, ExitCode::SUCCESS);
    assert!(stdout.is_empty());
    let err_text = String::from_utf8(stderr).unwrap();
    assert!(err_text.starts_with("CONFIG_INVALID:"));
}

#[test]
fn root_preflight_refuses_relative_managed_and_unknown_nonempty_dirs() {
    assert_eq!(
        preflight_root(Path::new("relative/dir"))
            .unwrap_err()
            .code(),
        ErrorCode::ConfigPathInvalid
    );
    let temp = tempfile::tempdir().unwrap();
    let unknown = temp.path().join("unknown");
    fs::create_dir(&unknown).unwrap();
    fs::write(unknown.join("mystery.txt"), b"keep").unwrap();
    assert_eq!(
        preflight_root(&unknown).unwrap_err().code(),
        ErrorCode::PathInvalid
    );

    let managed = temp.path().join("managed");
    fs::create_dir(&managed).unwrap();
    fs::write(managed.join("ocd.toml"), b"").unwrap();
    assert_eq!(
        preflight_root(&managed).unwrap_err().code(),
        ErrorCode::PathInvalid
    );
}

#[test]
fn portable_json_state_machine_and_token_rotation() {
    let temp = tempfile::tempdir().unwrap();
    let root = preflight_root(&temp.path().join("p1")).unwrap();
    ensure_root_exists_private(&root).unwrap();
    assert!(matches!(
        inspect_root_contents(&root).unwrap(),
        RootState::Fresh
    ));

    let mut guard = EphemeralRunGuard::new(&root);
    let first = prepare_locked_root(&root, &mut guard).unwrap();
    let id1 = first.instance_id;
    let token1 = first.deployer_token.expose().to_owned();
    assert!(root.join("portable.json").is_file());
    assert!(root.join("compute.toml").is_file());
    assert!(root.join("data/control.sqlite").is_file());
    assert!(root.join("run/keys/admin.token").is_file());
    assert!(root.join("run/keys/deployer.token").is_file());
    assert!(root.join("run/keys/read-only.token").is_file());
    assert!(!root.join("ocd.toml").exists());

    // Simulate clean stop deleting ephemeral tokens published by this run.
    drop(guard);
    assert!(!root.join("run/keys/deployer.token").exists());

    // Reopen preserves instance ID and rotates fresh distinct tokens.
    let mut reopen_guard = EphemeralRunGuard::new(&root);
    let second = prepare_locked_root(&root, &mut reopen_guard).unwrap();
    assert_eq!(second.instance_id, id1);
    assert_ne!(second.deployer_token.expose(), token1);
    let admin = fs::read_to_string(root.join("run/keys/admin.token")).unwrap();
    let deployer = fs::read_to_string(root.join("run/keys/deployer.token")).unwrap();
    let read_only = fs::read_to_string(root.join("run/keys/read-only.token")).unwrap();
    assert_ne!(admin.trim(), deployer.trim());
    assert_ne!(admin.trim(), read_only.trim());
    assert_ne!(deployer.trim(), read_only.trim());

    // Future schema version fails without modifying metadata.
    let future = serde_json::to_vec_pretty(&PortableMetadata {
        schema_version: PORTABLE_SCHEMA_VERSION + 1,
        phase: PortablePhase::Initialized,
        instance_id: Some(id1.to_string()),
    })
    .unwrap();
    fs::write(root.join(PORTABLE_METADATA_FILE), &future).unwrap();
    assert_eq!(
        inspect_root_contents(&root).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );
    assert_eq!(fs::read(root.join(PORTABLE_METADATA_FILE)).unwrap(), future);
}

#[test]
fn portable_initialization_resumes_from_initializing_marker() {
    let temp = tempfile::tempdir().unwrap();
    let root = preflight_root(&temp.path().join("resume")).unwrap();
    ensure_root_exists_private(&root).unwrap();
    let init_meta = serde_json::to_vec_pretty(&PortableMetadata {
        schema_version: PORTABLE_SCHEMA_VERSION,
        phase: PortablePhase::Initializing,
        instance_id: None,
    })
    .unwrap();
    fs::write(root.join(PORTABLE_METADATA_FILE), init_meta).unwrap();
    assert!(matches!(
        inspect_root_contents(&root).unwrap(),
        RootState::Initializing
    ));
    let mut guard = EphemeralRunGuard::new(&root);
    let prepared = prepare_locked_root(&root, &mut guard).unwrap();
    assert!(matches!(
        inspect_root_contents(&root).unwrap(),
        RootState::Initialized(id) if id == prepared.instance_id
    ));
}

#[test]
fn portable_config_validation_rejects_escape_and_global_auth() {
    let temp = tempfile::tempdir().unwrap();
    let root = preflight_root(&temp.path().join("cfg")).unwrap();
    ensure_root_exists_private(&root).unwrap();
    let toml = render_portable_config_toml(&root).unwrap();
    assert!(toml.contains("path = \"data\""));
    assert!(toml.contains("run/keys/deployer.token"));
    fs::write(root.join("compute.toml"), &toml).unwrap();
    let loaded = load_platform_config_from(&root.join("compute.toml"), &root).unwrap();
    validate_portable_config(&root, &loaded.config).unwrap();

    let mut bad_env = loaded.config.clone();
    bad_env.data.master_key_env = Some("MASTER_KEY".into());
    assert_eq!(
        validate_portable_config(&root, &bad_env)
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );

    let mut bad_ext = loaded.config.clone();
    bad_ext.extensions.insert(
        "escape".into(),
        open_compute_core::LocalExtensionConfig {
            path: temp.path().join("outside-ext"),
        },
    );
    assert_eq!(
        validate_portable_config(&root, &bad_ext)
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );

    let mut bad_auth = loaded.config.clone();
    bad_auth.auth.deployer_auth = open_compute_core::config::SecretReference {
        env: Some("GLOBAL_TOKEN".into()),
        file: None,
    };
    assert_eq!(
        validate_portable_config(&root, &bad_auth)
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );

    let mut bad_s3 = loaded.config.clone();
    bad_s3.object_storage = open_compute_core::config::ObjectStorageConfig::S3(
        open_compute_core::config::S3Config::default(),
    );
    assert_eq!(
        validate_portable_config(&root, &bad_s3).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );

    // Ensure missing control.sqlite on an initialized root refuses re-init.
    let meta = serde_json::to_vec_pretty(&PortableMetadata {
        schema_version: PORTABLE_SCHEMA_VERSION,
        phase: PortablePhase::Initialized,
        instance_id: Some(InstanceId::generate().to_string()),
    })
    .unwrap();
    fs::write(root.join(PORTABLE_METADATA_FILE), meta).unwrap();
    let mut guard = EphemeralRunGuard::new(&root);
    assert_eq!(
        prepare_locked_root(&root, &mut guard).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );
}

#[test]
fn cleanup_preserves_regular_run_files_and_only_removes_allowlisted_unix_sockets() {
    let temp = short_tempdir();
    let run_dir = temp.path().join("run");
    fs::create_dir_all(run_dir.join("keys")).unwrap();
    let keep_regular = run_dir.join("keep.txt");
    fs::write(&keep_regular, b"preserve").unwrap();
    let bindings_path = run_dir.join("bindings.sock");

    #[cfg(windows)]
    {
        fs::write(&bindings_path, b"regular-not-a-socket").unwrap();
        cleanup_ephemeral_run_files(temp.path(), &[], true);
        assert!(keep_regular.is_file());
        assert!(bindings_path.is_file());
    }

    #[cfg(unix)]
    {
        use std::os::unix::net::UnixListener;
        drop(UnixListener::bind(&bindings_path).unwrap());
        let preserved_sockets = ["binding.sock", "control.sock", "daemon.sock", "custom.sock"];
        for name in preserved_sockets {
            drop(UnixListener::bind(run_dir.join(name)).unwrap());
        }

        cleanup_ephemeral_run_files(temp.path(), &[], true);
        assert!(!bindings_path.exists());
        for name in preserved_sockets {
            assert!(run_dir.join(name).exists(), "{name} should be preserved");
        }
        assert!(keep_regular.is_file());

        // A regular file named after an allowlisted socket must never be deleted.
        fs::write(&bindings_path, b"regular-not-a-socket").unwrap();
        cleanup_ephemeral_run_files(temp.path(), &[], true);
        assert!(bindings_path.is_file());
    }
}

#[test]
fn portable_initialization_resumes_with_leftover_staging_file() {
    let temp = short_tempdir();
    let root = preflight_root(&temp.path().join("resume-staging")).unwrap();
    ensure_root_exists_private(&root).unwrap();
    let init_meta = serde_json::to_vec_pretty(&PortableMetadata {
        schema_version: PORTABLE_SCHEMA_VERSION,
        phase: PortablePhase::Initializing,
        instance_id: None,
    })
    .unwrap();
    fs::write(root.join(PORTABLE_METADATA_FILE), init_meta).unwrap();
    let temp_file = root.join(format!(".tmp-{}", uuid::Uuid::now_v7().as_hyphenated()));
    fs::write(&temp_file, b"partial-write").unwrap();

    assert!(matches!(
        inspect_root_contents(&root).unwrap(),
        RootState::Initializing
    ));
    let mut guard = EphemeralRunGuard::new(&root);
    let prepared = prepare_locked_root(&root, &mut guard).unwrap();
    assert!(!temp_file.exists());
    assert!(root.join("compute.toml").is_file());
    assert!(root.join("data/control.sqlite").is_file());
    assert!(matches!(
        inspect_root_contents(&root).unwrap(),
        RootState::Initialized(id) if id == prepared.instance_id
    ));

    // Once initialized, leftover atomic temp files and init staging files are rejected.
    let stale_temp = root.join(format!(".tmp-{}", uuid::Uuid::now_v7().as_hyphenated()));
    fs::write(&stale_temp, b"unexpected").unwrap();
    assert_eq!(
        inspect_root_contents(&root).unwrap_err().code(),
        ErrorCode::PathInvalid
    );
    fs::remove_file(&stale_temp).unwrap();
    fs::write(root.join(INIT_STAGING_FILE), b"{}").unwrap();
    assert_eq!(
        inspect_root_contents(&root).unwrap_err().code(),
        ErrorCode::PathInvalid
    );
}

#[test]
fn portable_initialization_resumes_from_init_staging_without_portable_json() {
    let temp = short_tempdir();
    let root = preflight_root(&temp.path().join("init-staging")).unwrap();
    ensure_root_exists_private(&root).unwrap();
    fs::write(root.join("ocd.lock"), b"").unwrap();
    fs::write(root.join(INIT_STAGING_FILE), b"{\"partial\":").unwrap();

    assert!(matches!(
        inspect_root_contents(&root).unwrap(),
        RootState::Initializing
    ));
    let mut guard = EphemeralRunGuard::new(&root);
    let prepared = prepare_locked_root(&root, &mut guard).unwrap();
    assert!(!root.join(INIT_STAGING_FILE).exists());
    assert!(root.join(PORTABLE_METADATA_FILE).is_file());
    assert!(matches!(
        inspect_root_contents(&root).unwrap(),
        RootState::Initialized(id) if id == prepared.instance_id
    ));

    // An uninitialized root containing only a generic atomic temp file is still rejected.
    let bad_root = preflight_root(&temp.path().join("generic-tmp-only")).unwrap();
    ensure_root_exists_private(&bad_root).unwrap();
    fs::write(bad_root.join("ocd.lock"), b"").unwrap();
    fs::write(
        bad_root.join(format!(".tmp-{}", uuid::Uuid::now_v7().as_hyphenated())),
        b"unknown",
    )
    .unwrap();
    assert_eq!(
        inspect_root_contents(&bad_root).unwrap_err().code(),
        ErrorCode::PathInvalid
    );
}

#[test]
fn reopen_rejects_mismatched_or_truncated_control_db_before_mutating() {
    let temp = short_tempdir();
    let root = preflight_root(&temp.path().join("reopen-check")).unwrap();
    ensure_root_exists_private(&root).unwrap();
    let mut first_guard = EphemeralRunGuard::new(&root);
    let first = prepare_locked_root(&root, &mut first_guard).unwrap();
    let token_path = root.join("run/keys/deployer.token");
    let token_before = fs::read(&token_path).unwrap();
    let db_path = root.join("data/control.sqlite");
    let db_before = fs::read(&db_path).unwrap();
    let cache_dir = root.join("cache");

    // Case 1: mismatched instance_id in portable.json.
    fs::remove_dir(&cache_dir).unwrap();
    let wrong_meta = serde_json::to_vec_pretty(&PortableMetadata {
        schema_version: PORTABLE_SCHEMA_VERSION,
        phase: PortablePhase::Initialized,
        instance_id: Some(InstanceId::generate().to_string()),
    })
    .unwrap();
    fs::write(root.join(PORTABLE_METADATA_FILE), wrong_meta).unwrap();
    let mut guard1 = EphemeralRunGuard::new(&root);
    assert_eq!(
        prepare_locked_root(&root, &mut guard1).unwrap_err().code(),
        ErrorCode::InstanceRegistryInvalid
    );
    drop(guard1);
    assert_eq!(fs::read(&token_path).unwrap(), token_before);
    assert_eq!(fs::read(&db_path).unwrap(), db_before);
    assert!(!cache_dir.exists());

    // Case 2: truncated/corrupt control.sqlite with matching instance_id.
    let matching_meta = serde_json::to_vec_pretty(&PortableMetadata {
        schema_version: PORTABLE_SCHEMA_VERSION,
        phase: PortablePhase::Initialized,
        instance_id: Some(first.instance_id.to_string()),
    })
    .unwrap();
    fs::write(root.join(PORTABLE_METADATA_FILE), matching_meta).unwrap();
    let corrupt_bytes = b"not-a-sqlite-db";
    fs::write(&db_path, corrupt_bytes).unwrap();
    let mut guard2 = EphemeralRunGuard::new(&root);
    assert_eq!(
        prepare_locked_root(&root, &mut guard2).unwrap_err().code(),
        ErrorCode::InstanceRegistryInvalid
    );
    drop(guard2);
    assert_eq!(fs::read(&token_path).unwrap(), token_before);
    assert_eq!(fs::read(&db_path).unwrap(), corrupt_bytes);
    assert!(!cache_dir.exists());
}

#[test]
fn reopen_sees_committed_uncheckpointed_wal_state() {
    let temp = short_tempdir();
    let root = preflight_root(&temp.path().join("reopen-wal")).unwrap();
    ensure_root_exists_private(&root).unwrap();
    let mut first_guard = EphemeralRunGuard::new(&root);
    let first = prepare_locked_root(&root, &mut first_guard).unwrap();
    drop(first_guard);

    let db_path = root.join("data/control.sqlite");
    let writer = rusqlite::Connection::open(&db_path).unwrap();
    writer.pragma_update(None, "journal_mode", "WAL").unwrap();
    writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    let wal_id = InstanceId::generate();
    writer
        .execute(
            "UPDATE instance_identity SET instance_id = ?1",
            [wal_id.to_string()],
        )
        .unwrap();
    let wal_path = root.join("data/control.sqlite-wal");
    assert!(
        fs::metadata(&wal_path).unwrap().len() > 0,
        "expected uncheckpointed WAL frames"
    );

    // Keep `writer` open so SQLite does not checkpoint on close.
    // Immutable inspection still sees the pre-WAL identity in the main database file.
    let (_, immutable_id) =
        open_compute_storage::inspect::inspect_control_db(&db_path, 5_000).unwrap();
    assert_eq!(immutable_id.instance_id, first.instance_id);

    // Reopen must observe the committed WAL frame: stale portable.json fails.
    let mut stale_guard = EphemeralRunGuard::new(&root);
    assert_eq!(
        prepare_locked_root(&root, &mut stale_guard)
            .unwrap_err()
            .code(),
        ErrorCode::InstanceRegistryInvalid
    );
    drop(stale_guard);

    // Updating portable.json to match the committed WAL identity allows reopen to succeed.
    let wal_meta = serde_json::to_vec_pretty(&PortableMetadata {
        schema_version: PORTABLE_SCHEMA_VERSION,
        phase: PortablePhase::Initialized,
        instance_id: Some(wal_id.to_string()),
    })
    .unwrap();
    fs::write(root.join(PORTABLE_METADATA_FILE), wal_meta).unwrap();
    let mut wal_guard = EphemeralRunGuard::new(&root);
    let reopened = prepare_locked_root(&root, &mut wal_guard).unwrap();
    assert_eq!(reopened.instance_id, wal_id);
    drop(wal_guard);
    drop(writer);
}

#[test]
fn ephemeral_run_guard_cleans_only_published_tokens_on_drop() {
    let temp = short_tempdir();
    let keys_dir = temp.path().join("run/keys");
    fs::create_dir_all(&keys_dir).unwrap();
    for name in ["admin.token", "deployer.token", "read-only.token"] {
        fs::write(keys_dir.join(name), b"secret\n").unwrap();
    }
    // Unarmed guard must leave pre-existing tokens intact.
    {
        let _guard = EphemeralRunGuard::new(temp.path());
    }
    for name in ["admin.token", "deployer.token", "read-only.token"] {
        assert!(keys_dir.join(name).is_file(), "{name} should be preserved");
    }

    // Recorded tokens are removed on drop; unrecorded ones stay intact.
    {
        let mut guard = EphemeralRunGuard::new(temp.path());
        guard.record_published_token("admin.token");
        guard.record_published_token("deployer.token");
    }
    assert!(!keys_dir.join("admin.token").exists());
    assert!(!keys_dir.join("deployer.token").exists());
    assert!(keys_dir.join("read-only.token").is_file());
}

fn write_private_token_files(keys_dir: &Path) -> Vec<(&'static str, Vec<u8>)> {
    let entries = vec![
        ("admin.token", b"pre-existing-admin\n".to_vec()),
        ("deployer.token", b"pre-existing-deployer\n".to_vec()),
        ("read-only.token", b"pre-existing-read-only\n".to_vec()),
    ];
    for (name, bytes) in &entries {
        let path = keys_dir.join(name);
        fs::write(&path, bytes).unwrap();
        open_compute_host::set_private_file_permissions(&path).unwrap();
    }
    entries
}

fn create_dir_link(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let link_arg = link.to_string_lossy().replace('/', "\\");
        let target_arg = target.to_string_lossy().replace('/', "\\");
        let status = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J", &link_arg, &target_arg])
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed: {status}");
    }
}

#[tokio::test]
async fn run_portable_preserves_tokens_when_port_is_occupied() {
    let temp = short_tempdir();
    let root = preflight_root(&temp.path().join("occupied-port")).unwrap();
    ensure_root_exists_private(&root).unwrap();
    let mut init_guard = EphemeralRunGuard::new(&root);
    let _ = prepare_locked_root(&root, &mut init_guard).unwrap();
    drop(init_guard);

    let keys_dir = root.join("run/keys");
    let expected = write_private_token_files(&keys_dir);
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listen_addr = occupied.local_addr().unwrap();

    let (_tx, rx) = watch::channel(false);
    let mut stdout = Vec::new();
    let err = run_portable_with_shutdown(
        PortableArgs {
            data_dir: root.clone(),
            listen: listen_addr.to_string(),
            lifetime_stdin: false,
        },
        listen_addr,
        &mut stdout,
        rx,
    )
    .await
    .unwrap_err();
    assert!(!err.message().is_empty());
    for (name, bytes) in expected {
        assert_eq!(fs::read(keys_dir.join(name)).unwrap(), bytes);
    }
    drop(occupied);
}

#[tokio::test]
async fn run_portable_preserves_tokens_on_instance_id_mismatch() {
    let temp = short_tempdir();
    let root = preflight_root(&temp.path().join("id-mismatch")).unwrap();
    ensure_root_exists_private(&root).unwrap();
    let mut init_guard = EphemeralRunGuard::new(&root);
    let _ = prepare_locked_root(&root, &mut init_guard).unwrap();
    drop(init_guard);

    let keys_dir = root.join("run/keys");
    let expected = write_private_token_files(&keys_dir);
    let wrong_meta = serde_json::to_vec_pretty(&PortableMetadata {
        schema_version: PORTABLE_SCHEMA_VERSION,
        phase: PortablePhase::Initialized,
        instance_id: Some(InstanceId::generate().to_string()),
    })
    .unwrap();
    fs::write(root.join(PORTABLE_METADATA_FILE), wrong_meta).unwrap();

    let listen_addr = validate_listen("127.0.0.1:0").unwrap();
    let (_tx, rx) = watch::channel(false);
    let mut stdout = Vec::new();
    let err = run_portable_with_shutdown(
        PortableArgs {
            data_dir: root.clone(),
            listen: "127.0.0.1:0".to_owned(),
            lifetime_stdin: false,
        },
        listen_addr,
        &mut stdout,
        rx,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::InstanceRegistryInvalid);
    for (name, bytes) in expected {
        assert_eq!(fs::read(keys_dir.join(name)).unwrap(), bytes);
    }
}

#[tokio::test]
async fn run_portable_rejects_redirected_keys_dir_without_touching_external_token() {
    let temp = short_tempdir();
    let root = preflight_root(&temp.path().join("redirected-keys")).unwrap();
    ensure_root_exists_private(&root).unwrap();
    let mut init_guard = EphemeralRunGuard::new(&root);
    let _ = prepare_locked_root(&root, &mut init_guard).unwrap();
    drop(init_guard);

    let external_dir = temp.path().join("external-keys");
    fs::create_dir(&external_dir).unwrap();
    let external_token = external_dir.join("admin.token");
    fs::write(&external_token, b"external-secret\n").unwrap();
    open_compute_host::set_private_file_permissions(&external_token).unwrap();

    let keys_dir = root.join("run/keys");
    fs::remove_dir_all(&keys_dir).unwrap();
    create_dir_link(&external_dir, &keys_dir);

    let listen_addr = validate_listen("127.0.0.1:0").unwrap();
    let (_tx, rx) = watch::channel(false);
    let mut stdout = Vec::new();
    let err = run_portable_with_shutdown(
        PortableArgs {
            data_dir: root.clone(),
            listen: "127.0.0.1:0".to_owned(),
            lifetime_stdin: false,
        },
        listen_addr,
        &mut stdout,
        rx,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ConfigInvalid);
    assert_eq!(fs::read(&external_token).unwrap(), b"external-secret\n");
    cleanup_ephemeral_run_files(&root, &["admin.token"], true);
    assert_eq!(fs::read(&external_token).unwrap(), b"external-secret\n");

    #[cfg(unix)]
    fs::remove_file(&keys_dir).unwrap();
    #[cfg(windows)]
    fs::remove_dir(&keys_dir).unwrap();
}

#[test]
fn guard_drop_after_prepare_locked_root_removes_published_tokens() {
    let temp = short_tempdir();
    let root = preflight_root(&temp.path().join("post-rotation-drop")).unwrap();
    ensure_root_exists_private(&root).unwrap();
    let mut guard = EphemeralRunGuard::new(&root);
    let _prepared = prepare_locked_root(&root, &mut guard).unwrap();
    for name in ["admin.token", "deployer.token", "read-only.token"] {
        assert!(root.join("run/keys").join(name).is_file());
    }
    drop(guard);
    for name in ["admin.token", "deployer.token", "read-only.token"] {
        assert!(
            !root.join("run/keys").join(name).exists(),
            "{name} should be removed after post-rotation drop"
        );
    }
}

#[test]
fn clean_root_atomic_temps_rejects_temp_directory() {
    let temp = short_tempdir();
    let temp_dir = temp
        .path()
        .join(format!(".tmp-{}", uuid::Uuid::now_v7().as_hyphenated()));
    fs::create_dir(&temp_dir).unwrap();
    let err = clean_root_atomic_temps(temp.path()).unwrap_err();
    assert_eq!(err.code(), ErrorCode::PathInvalid);
    assert!(temp_dir.is_dir());
}

#[test]
fn atomic_write_with_on_publish_runs_callback_after_rename() {
    let temp = short_tempdir();
    let target = temp.path().join("token.txt");
    let mut saw_published_file = false;
    open_compute_storage::fs::atomic_write_with_on_publish(&target, b"value\n", || {
        saw_published_file = fs::read(&target).ok().as_deref() == Some(b"value\n");
    })
    .unwrap();
    assert!(saw_published_file);
    assert_eq!(fs::read(&target).unwrap(), b"value\n");
}

#[cfg(unix)]
#[test]
fn preflight_root_accepts_fresh_root_under_symlinked_parent() {
    let temp = short_tempdir();
    let real_parent = temp.path().join("real-parent");
    fs::create_dir(&real_parent).unwrap();
    let link_parent = temp.path().join("link-parent");
    std::os::unix::fs::symlink(&real_parent, &link_parent).unwrap();

    let resolved = preflight_root(&link_parent.join("fresh-root")).unwrap();
    let expected = crate::config_load::canonicalize_path(&real_parent)
        .unwrap()
        .join("fresh-root");
    assert_eq!(resolved, expected);
}

#[path = "tests_coverage.rs"]
mod coverage;
