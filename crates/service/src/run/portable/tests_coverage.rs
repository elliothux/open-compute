use super::super::config::{
    load_and_validate_portable_config, normalize_with_existing, path_has_prefix, paths_equal,
    render_portable_config_toml, validate_portable_config,
};
use super::super::ready::{emit_ready, wait_until_ready};
use super::super::root::{
    EphemeralRunGuard, INIT_STAGING_FILE, PORTABLE_METADATA_FILE, PORTABLE_SCHEMA_VERSION,
    PortableMetadata, PortablePhase, RootState, clean_root_atomic_temps,
    cleanup_ephemeral_run_files, ensure_root_exists_private, inspect_root_contents, preflight_root,
    prepare_locked_root, read_metadata, validate_listen,
};
use super::super::stdin_watch::start_if_enabled;
use super::super::{
    PortableArgs, flatten_instance_result, format_origin, run_portable, run_portable_with_shutdown,
    spawn_stop_signal_watcher,
};
use super::short_tempdir;
use crate::health::HealthCoordinator;
use crate::http::{HttpState, RouteLease, SharedRoutes};
use crate::metrics::MetricsRegistry;
use open_compute_core::config::{
    ExternalIngressConfig, PrivateHttpServiceConfig, PublicDomainConfig, SecretReference,
};
use open_compute_core::{
    ComponentState, ErrorCode, InstanceId, MetricsConfig, PlatformError, ReadinessReason,
    SecretString,
};
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::watch;
#[test]
fn preflight_root_rejects_parent_dir_root_file_missing_parent_and_managed_roots() {
    let temp = short_tempdir();
    let with_parent = temp.path().join("sub").join("..").join("root");
    assert_eq!(
        preflight_root(&with_parent).unwrap_err().code(),
        ErrorCode::ConfigPathInvalid
    );

    let fs_root = if cfg!(windows) {
        Path::new(r"C:\")
    } else {
        Path::new("/")
    };
    assert_eq!(
        preflight_root(fs_root).unwrap_err().code(),
        ErrorCode::ConfigPathInvalid
    );

    let file_root = temp.path().join("not-a-dir");
    fs::write(&file_root, b"file").unwrap();
    assert_eq!(
        preflight_root(&file_root).unwrap_err().code(),
        ErrorCode::PathInvalid
    );
    assert_eq!(
        preflight_root(&file_root.join("child")).unwrap_err().code(),
        if cfg!(windows) {
            ErrorCode::ConfigPathInvalid
        } else {
            ErrorCode::PathInvalid
        }
    );

    let missing_parent = temp.path().join("missing-parent").join("child");
    assert_eq!(
        preflight_root(&missing_parent).unwrap_err().code(),
        ErrorCode::ConfigPathInvalid
    );

    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let nul_path = Path::new(OsStr::from_bytes(b"/tmp/ocp-\0bad"));
        assert_eq!(
            preflight_root(nul_path).unwrap_err().code(),
            ErrorCode::ConfigPathInvalid
        );

        let real_dir = temp.path().join("real-root");
        fs::create_dir(&real_dir).unwrap();
        let link_root = temp.path().join("link-root");
        std::os::unix::fs::symlink(&real_dir, &link_root).unwrap();
        assert_eq!(
            preflight_root(&link_root).unwrap_err().code(),
            ErrorCode::PathInvalid
        );

        let long_parent = temp.path().join("a".repeat(120));
        fs::create_dir_all(&long_parent).unwrap();
        assert_eq!(
            preflight_root(&long_parent.join("root"))
                .unwrap_err()
                .code(),
            ErrorCode::ConfigPathInvalid
        );

        let system_managed = Path::new(crate::instance_registry::SYSTEM_REGISTRY_ROOT);
        assert_eq!(
            preflight_root(&system_managed.join("portable-test"))
                .unwrap_err()
                .code(),
            ErrorCode::PathInvalid
        );
        if let Ok(home) = crate::instance_registry::user_home_for_uid() {
            assert_eq!(
                preflight_root(&home.join(".open-compute").join("portable-test"))
                    .unwrap_err()
                    .code(),
                ErrorCode::PathInvalid
            );
        }
    }

    #[cfg(windows)]
    {
        let bad_syntax = Path::new(r"C:\tmp\ocp:stream");
        assert_eq!(
            preflight_root(bad_syntax).unwrap_err().code(),
            ErrorCode::ConfigPathInvalid
        );
        if let Ok(system_root) = open_compute_host::system_data_root() {
            assert_eq!(
                preflight_root(&system_root.join("portable-test"))
                    .unwrap_err()
                    .code(),
                ErrorCode::PathInvalid
            );
        }
        if let Ok(user_root) = open_compute_host::user_data_root() {
            assert_eq!(
                preflight_root(&user_root.join("portable-test"))
                    .unwrap_err()
                    .code(),
                ErrorCode::PathInvalid
            );
        }
    }
}

#[test]
fn ensure_root_exists_private_rejects_non_dir_and_uncreatable_path() {
    let temp = short_tempdir();
    let file_path = temp.path().join("file-root");
    fs::write(&file_path, b"data").unwrap();
    assert_eq!(
        ensure_root_exists_private(&file_path).unwrap_err().code(),
        ErrorCode::PathInvalid
    );
    assert_eq!(
        ensure_root_exists_private(&file_path.join("child"))
            .unwrap_err()
            .code(),
        ErrorCode::PathInvalid
    );

    #[cfg(unix)]
    {
        let real_dir = temp.path().join("real-dir");
        fs::create_dir(&real_dir).unwrap();
        let link = temp.path().join("link-dir");
        std::os::unix::fs::symlink(&real_dir, &link).unwrap();
        assert_eq!(
            ensure_root_exists_private(&link).unwrap_err().code(),
            ErrorCode::PathInvalid
        );
    }
}

#[test]
fn inspect_root_contents_rejects_malformed_and_unexpected_entries() {
    let temp = short_tempdir();

    // Managed markers.
    for marker in ["install-receipt.json", "instances"] {
        let dir = temp.path().join(format!("marker-{marker}"));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(marker), b"").unwrap();
        assert_eq!(
            inspect_root_contents(&dir).unwrap_err().code(),
            ErrorCode::PathInvalid,
            "marker {marker} should be rejected"
        );
    }

    // Non-regular entries for reserved names.
    for (name, expected_code) in [
        (INIT_STAGING_FILE, ErrorCode::PathInvalid),
        ("ocd.lock", ErrorCode::PathInvalid),
        (PORTABLE_METADATA_FILE, ErrorCode::ConfigInvalid),
    ] {
        let dir = temp.path().join(format!("dir-{name}"));
        fs::create_dir_all(dir.join(name)).unwrap();
        assert_eq!(
            inspect_root_contents(&dir).unwrap_err().code(),
            expected_code,
            "directory named {name} should be rejected"
        );
    }

    let tmp_dir_root = temp.path().join("tmp-dir-root");
    fs::create_dir_all(tmp_dir_root.join(format!(".tmp-{}", uuid::Uuid::now_v7().as_hyphenated())))
        .unwrap();
    assert_eq!(
        inspect_root_contents(&tmp_dir_root).unwrap_err().code(),
        ErrorCode::PathInvalid
    );

    #[cfg(unix)]
    {
        let link_root = temp.path().join("symlink-entry");
        fs::create_dir(&link_root).unwrap();
        let target = temp.path().join("outside");
        fs::write(&target, b"x").unwrap();
        std::os::unix::fs::symlink(&target, link_root.join("cache")).unwrap();
        assert_eq!(
            inspect_root_contents(&link_root).unwrap_err().code(),
            ErrorCode::PathInvalid
        );
    }

    // Invalid portable.json states and metadata payloads.
    let meta_root = temp.path().join("meta-cases");
    fs::create_dir(&meta_root).unwrap();
    let meta_path = meta_root.join(PORTABLE_METADATA_FILE);

    let init_with_id = serde_json::to_vec(&PortableMetadata {
        schema_version: PORTABLE_SCHEMA_VERSION,
        phase: PortablePhase::Initializing,
        instance_id: Some(InstanceId::generate().to_string()),
    })
    .unwrap();
    fs::write(&meta_path, init_with_id).unwrap();
    assert_eq!(
        inspect_root_contents(&meta_root).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );

    let initialized_missing_id = serde_json::to_vec(&PortableMetadata {
        schema_version: PORTABLE_SCHEMA_VERSION,
        phase: PortablePhase::Initialized,
        instance_id: None,
    })
    .unwrap();
    fs::write(&meta_path, initialized_missing_id).unwrap();
    assert_eq!(
        inspect_root_contents(&meta_root).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );

    let initialized_bad_id = serde_json::to_vec(&PortableMetadata {
        schema_version: PORTABLE_SCHEMA_VERSION,
        phase: PortablePhase::Initialized,
        instance_id: Some("not-an-instance-id".to_owned()),
    })
    .unwrap();
    fs::write(&meta_path, initialized_bad_id).unwrap();
    assert_eq!(
        inspect_root_contents(&meta_root).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );

    fs::write(&meta_path, b"{not-json").unwrap();
    assert_eq!(
        read_metadata(&meta_path).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );

    fs::write(
        &meta_path,
        br#"{"schema_version":1,"phase":"initializing","instance_id":null,"extra":true}"#,
    )
    .unwrap();
    assert_eq!(
        read_metadata(&meta_path).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );

    fs::write(&meta_path, vec![b' '; 17 * 1024]).unwrap();
    assert_eq!(
        read_metadata(&meta_path).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );

    assert_eq!(
        read_metadata(&meta_root.join("missing.json"))
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );
    let meta_as_dir = temp.path().join("meta-as-dir");
    fs::create_dir(&meta_as_dir).unwrap();
    assert_eq!(
        read_metadata(&meta_as_dir).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );

    #[cfg(unix)]
    {
        let meta_link = temp.path().join("meta-link.json");
        std::os::unix::fs::symlink(&meta_path, &meta_link).unwrap();
        assert_eq!(
            read_metadata(&meta_link).unwrap_err().code(),
            ErrorCode::ConfigInvalid
        );
    }
}

#[test]
fn prepare_locked_root_handles_existing_config_staging_recovery_and_bad_tokens() {
    let temp = short_tempdir();

    // Case 1: resume from Initializing with a pre-existing valid compute.toml and staging artifacts.
    let resume_root = preflight_root(&temp.path().join("resume-existing-cfg")).unwrap();
    ensure_root_exists_private(&resume_root).unwrap();
    let init_meta = serde_json::to_vec_pretty(&PortableMetadata {
        schema_version: PORTABLE_SCHEMA_VERSION,
        phase: PortablePhase::Initializing,
        instance_id: None,
    })
    .unwrap();
    fs::write(resume_root.join(PORTABLE_METADATA_FILE), init_meta).unwrap();
    let toml = render_portable_config_toml(&resume_root).unwrap();
    fs::write(resume_root.join("compute.toml"), toml).unwrap();
    fs::create_dir_all(resume_root.join("data/runtime/extensions/ext-a")).unwrap();
    fs::write(resume_root.join("data/runtime/child.staging"), b"").unwrap();
    fs::write(
        resume_root.join("data/runtime/extensions/ext-a/provider.staging"),
        b"",
    )
    .unwrap();
    fs::write(
        resume_root.join("data/runtime/extensions/not-a-dir"),
        b"skip",
    )
    .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        resume_root.join("data/runtime/extensions/ext-a"),
        resume_root.join("data/runtime/extensions/link-ext"),
    )
    .unwrap();

    let mut guard = EphemeralRunGuard::new(&resume_root);
    let prepared = prepare_locked_root(&resume_root, &mut guard).unwrap();
    assert!(resume_root.join("data/control.sqlite").is_file());
    assert!(matches!(
        inspect_root_contents(&resume_root).unwrap(),
        RootState::Initialized(id) if id == prepared.instance_id
    ));
    drop(guard);

    // Case 2: reopen rejects missing master.key and non-regular compute.toml.
    let master_key = resume_root.join("data/keys/master.key");
    let master_bytes = fs::read(&master_key).unwrap();
    fs::remove_file(&master_key).unwrap();
    let mut missing_key_guard = EphemeralRunGuard::new(&resume_root);
    assert_eq!(
        prepare_locked_root(&resume_root, &mut missing_key_guard)
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );
    drop(missing_key_guard);
    fs::write(&master_key, master_bytes).unwrap();
    open_compute_host::set_private_file_permissions(&master_key).unwrap();

    let cfg_path = resume_root.join("compute.toml");
    let cfg_bytes = fs::read(&cfg_path).unwrap();
    fs::remove_file(&cfg_path).unwrap();
    fs::create_dir(&cfg_path).unwrap();
    let mut dir_cfg_guard = EphemeralRunGuard::new(&resume_root);
    assert_eq!(
        prepare_locked_root(&resume_root, &mut dir_cfg_guard)
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );
    drop(dir_cfg_guard);
    fs::remove_dir(&cfg_path).unwrap();
    fs::write(&cfg_path, cfg_bytes).unwrap();

    // Case 3: token path replaced with directory fails before mutating metadata.
    let admin_token = resume_root.join("run/keys/admin.token");
    fs::create_dir(&admin_token).unwrap();
    let mut bad_token_guard = EphemeralRunGuard::new(&resume_root);
    assert_eq!(
        prepare_locked_root(&resume_root, &mut bad_token_guard)
            .unwrap_err()
            .code(),
        ErrorCode::PathInvalid
    );
    drop(bad_token_guard);
    fs::remove_dir(&admin_token).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(&admin_token, b"world-readable\n").unwrap();
        fs::set_permissions(&admin_token, fs::Permissions::from_mode(0o644)).unwrap();
        let mut perm_guard = EphemeralRunGuard::new(&resume_root);
        assert_eq!(
            prepare_locked_root(&resume_root, &mut perm_guard)
                .unwrap_err()
                .code(),
            ErrorCode::PathInvalid
        );
        drop(perm_guard);
        fs::remove_file(&admin_token).unwrap();

        let outside_tok = temp.path().join("outside.token");
        fs::write(&outside_tok, b"keep\n").unwrap();
        std::os::unix::fs::symlink(&outside_tok, &admin_token).unwrap();
        let mut link_guard = EphemeralRunGuard::new(&resume_root);
        assert_eq!(
            prepare_locked_root(&resume_root, &mut link_guard)
                .unwrap_err()
                .code(),
            ErrorCode::PathInvalid
        );
        drop(link_guard);
        fs::remove_file(&admin_token).unwrap();
    }

    // Case 4: Initializing with compute.toml as a directory fails cleanly.
    let bad_cfg_root = preflight_root(&temp.path().join("init-dir-cfg")).unwrap();
    ensure_root_exists_private(&bad_cfg_root).unwrap();
    fs::write(
        bad_cfg_root.join(PORTABLE_METADATA_FILE),
        serde_json::to_vec(&PortableMetadata {
            schema_version: PORTABLE_SCHEMA_VERSION,
            phase: PortablePhase::Initializing,
            instance_id: None,
        })
        .unwrap(),
    )
    .unwrap();
    fs::create_dir(bad_cfg_root.join("compute.toml")).unwrap();
    let mut bad_cfg_guard = EphemeralRunGuard::new(&bad_cfg_root);
    assert_eq!(
        prepare_locked_root(&bad_cfg_root, &mut bad_cfg_guard)
            .unwrap_err()
            .code(),
        ErrorCode::PathInvalid
    );
}

#[test]
fn ephemeral_guard_deduplicates_and_cleanup_skips_missing_or_invalid_roots() {
    let temp = short_tempdir();
    let root = temp.path().join("cleanup-root");
    fs::create_dir_all(root.join("run/keys")).unwrap();
    fs::write(root.join("run/keys/admin.token"), b"a\n").unwrap();

    let mut guard = EphemeralRunGuard::new(&root);
    guard.record_published_token("admin.token");
    guard.record_published_token("admin.token");
    guard.arm_socket_cleanup();
    drop(guard);
    assert!(!root.join("run/keys/admin.token").exists());

    // Early return when nothing to clean.
    cleanup_ephemeral_run_files(&temp.path().join("nonexistent"), &[], false);
    // Missing root / missing run dir are safely ignored.
    cleanup_ephemeral_run_files(&temp.path().join("nonexistent"), &["admin.token"], true);
    let no_run = temp.path().join("no-run");
    fs::create_dir(&no_run).unwrap();
    cleanup_ephemeral_run_files(&no_run, &["admin.token"], true);

    // Non-temp files stay untouched while valid .tmp-<uuid> files are removed.
    let keep = no_run.join("keep.txt");
    let stale_tmp = no_run.join(format!(".tmp-{}", uuid::Uuid::now_v7().as_hyphenated()));
    fs::write(&keep, b"stay").unwrap();
    fs::write(&stale_tmp, b"drop").unwrap();
    clean_root_atomic_temps(&no_run).unwrap();
    assert!(keep.is_file());
    assert!(!stale_tmp.exists());

    #[cfg(unix)]
    {
        use std::os::unix::net::UnixListener;
        let run_dir = root.join("run");
        for name in [
            "ingress.sock",
            "source.sock",
            "observability.sock",
            "prepare.sock",
        ] {
            drop(UnixListener::bind(run_dir.join(name)).unwrap());
        }
        cleanup_ephemeral_run_files(&root, &[], true);
        for name in [
            "ingress.sock",
            "source.sock",
            "observability.sock",
            "prepare.sock",
        ] {
            assert!(!run_dir.join(name).exists(), "{name} should be removed");
        }

        let target = temp.path().join("tmp-target");
        fs::write(&target, b"keep").unwrap();
        let tmp_link = no_run.join(format!(".tmp-{}", uuid::Uuid::now_v7().as_hyphenated()));
        std::os::unix::fs::symlink(&target, &tmp_link).unwrap();
        assert_eq!(
            clean_root_atomic_temps(&no_run).unwrap_err().code(),
            ErrorCode::PathInvalid
        );
        assert!(target.is_file());
    }
}

#[test]
fn load_and_validate_portable_config_rejects_missing_dir_and_bad_configs() {
    let temp = short_tempdir();
    let root = preflight_root(&temp.path().join("cfg-extra")).unwrap();
    ensure_root_exists_private(&root).unwrap();

    // Missing compute.toml.
    assert_eq!(
        load_and_validate_portable_config(&root).unwrap_err().code(),
        ErrorCode::ConfigPathInvalid
    );

    // compute.toml as directory.
    let cfg_path = root.join("compute.toml");
    fs::create_dir(&cfg_path).unwrap();
    assert_eq!(
        load_and_validate_portable_config(&root).unwrap_err().code(),
        ErrorCode::ConfigPathInvalid
    );
    fs::remove_dir(&cfg_path).unwrap();

    #[cfg(unix)]
    {
        let outside = temp.path().join("outside.toml");
        fs::write(&outside, b"").unwrap();
        std::os::unix::fs::symlink(&outside, &cfg_path).unwrap();
        assert_eq!(
            load_and_validate_portable_config(&root).unwrap_err().code(),
            ErrorCode::ConfigPathInvalid
        );
        fs::remove_file(&cfg_path).unwrap();
    }

    let toml = render_portable_config_toml(&root).unwrap();
    fs::write(&cfg_path, &toml).unwrap();
    let loaded = load_and_validate_portable_config(&root).unwrap();

    // Unavailable root.
    assert_eq!(
        validate_portable_config(&temp.path().join("gone"), &loaded.config)
            .unwrap_err()
            .code(),
        ErrorCode::PathInvalid
    );

    // public_gateway forbidden.
    let mut bad_gw = loaded.config.clone();
    bad_gw.public_gateway = Some(PublicDomainConfig {
        base_domain: "example.com".to_owned(),
    });
    assert_eq!(
        validate_portable_config(&root, &bad_gw).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );

    // external_ingress forbidden.
    let mut bad_ingress = loaded.config.clone();
    bad_ingress.external_ingress = Some(ExternalIngressConfig {
        hostnames: vec!["app.example.com".to_owned()],
    });
    assert_eq!(
        validate_portable_config(&root, &bad_ingress)
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );

    // data.path must equal <root>/data.
    let mut bad_data = loaded.config.clone();
    bad_data.data.path = root.join("other-data");
    assert_eq!(
        validate_portable_config(&root, &bad_data)
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );

    // Auth missing file reference.
    let mut bad_auth_missing = loaded.config.clone();
    bad_auth_missing.auth.deployer_auth = SecretReference {
        env: None,
        file: None,
    };
    assert_eq!(
        validate_portable_config(&root, &bad_auth_missing)
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );

    // Auth pointing to wrong token file.
    let mut bad_auth_wrong = loaded.config.clone();
    bad_auth_wrong.auth.read_only_auth = SecretReference {
        env: None,
        file: Some(root.join("run/keys/deployer.token")),
    };
    assert_eq!(
        validate_portable_config(&root, &bad_auth_wrong)
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );

    // Relative and parent-dir extension paths rejected.
    let mut bad_ext_rel = loaded.config.clone();
    bad_ext_rel.extensions.insert(
        "rel".into(),
        open_compute_core::LocalExtensionConfig {
            path: Path::new("extensions/rel").to_path_buf(),
        },
    );
    assert_eq!(
        validate_portable_config(&root, &bad_ext_rel)
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );
    let mut bad_ext_dotdot = loaded.config.clone();
    bad_ext_dotdot.extensions.insert(
        "dotdot".into(),
        open_compute_core::LocalExtensionConfig {
            path: root.join("extensions").join("..").join("data"),
        },
    );
    assert_eq!(
        validate_portable_config(&root, &bad_ext_dotdot)
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );

    // private_services credential validation.
    let mut svc_env = loaded.config.clone();
    svc_env.private_services.insert(
        "svc".into(),
        PrivateHttpServiceConfig {
            scheme: "https".into(),
            host: "127.0.0.1".into(),
            port: 443,
            path_prefixes: vec!["/".into()],
            methods: BTreeSet::from(["GET".into()]),
            credential_header: None,
            credential: Some(SecretReference {
                env: Some("GLOBAL_SVC_KEY".into()),
                file: None,
            }),
            allow: Vec::new(),
        },
    );
    assert_eq!(
        validate_portable_config(&root, &svc_env)
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );

    let mut svc_escape = svc_env.clone();
    svc_escape
        .private_services
        .get_mut("svc")
        .unwrap()
        .credential = Some(SecretReference {
        env: None,
        file: Some(temp.path().join("outside.secret")),
    });
    assert_eq!(
        validate_portable_config(&root, &svc_escape)
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );

    let mut svc_ok = svc_env;
    svc_ok.private_services.get_mut("svc").unwrap().credential = Some(SecretReference {
        env: None,
        file: Some(root.join("run/keys/svc.token")),
    });
    validate_portable_config(&root, &svc_ok).unwrap();

    #[cfg(unix)]
    {
        fs::create_dir_all(root.join("data")).unwrap();
        let outside = temp.path().join("outside-master.key");
        fs::write(&outside, b"k").unwrap();
        let link_key = root.join("data/linked-master.key");
        std::os::unix::fs::symlink(&outside, &link_key).unwrap();
        let mut bad_link = loaded.config.clone();
        bad_link.data.master_key_file = link_key;
        assert_eq!(
            validate_portable_config(&root, &bad_link)
                .unwrap_err()
                .code(),
            ErrorCode::ConfigInvalid
        );
    }

    // normalize_with_existing, paths_equal, path_has_prefix.
    let nested = root.join("a/b/c");
    let normalized = normalize_with_existing(&nested).unwrap();
    let expected_root = crate::config_load::canonicalize_path(&root).unwrap();
    assert_eq!(normalized, expected_root.join("a/b/c"));
    assert!(paths_equal(&normalized, &expected_root.join("a/b/c")));
    assert!(path_has_prefix(&normalized, &expected_root));
    assert_eq!(
        normalize_with_existing(Path::new("")).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );
}

fn ready_routes_for_test(instance_id: InstanceId) -> (SharedRoutes, RouteLease) {
    let temp = short_tempdir();
    let write_secret = |name: &str, value: &str| {
        let path = temp.path().join(name);
        fs::write(&path, value).unwrap();
        open_compute_host::set_private_file_permissions(&path).unwrap();
        SecretReference {
            env: None,
            file: Some(path),
        }
    };
    let health = HealthCoordinator::new();
    for component in health.snapshot().components {
        health
            .set_component(
                component.name,
                ComponentState::Healthy,
                Some(ReadinessReason::Ready),
            )
            .unwrap();
    }
    let metrics =
        Arc::new(MetricsRegistry::new(&MetricsConfig::default(), "test", "test").unwrap());
    let server = open_compute_core::DaemonServerConfig {
        admin_auth: write_secret("admin.token", "portable-admin-secret\n"),
        ..open_compute_core::DaemonServerConfig::default()
    };
    let auth = open_compute_core::config::InstanceAuthConfig {
        deployer_auth: write_secret("deployer.token", "portable-deployer-secret\n"),
        read_only_auth: write_secret("read-only.token", "portable-readonly-secret\n"),
    };
    let state =
        HttpState::for_test_with_auth(health, metrics, false, false, &server, &auth).unwrap();
    let routes = SharedRoutes::new(None, 1024);
    let lease = routes.insert(instance_id, state, None).unwrap();
    (routes, lease)
}

#[derive(Clone, Copy)]
enum StubProbeMode {
    Ok,
    AccountStatus500,
    AccountBadJson,
    AccountSuccessFalse,
    AccountWrongId,
    AccountOversized,
    CapsBadJson,
    CapsSuccessFalse,
    CapsInvalidSemver,
    CapsTooLongVersion,
}

async fn spawn_ready_stub(
    expected_id: InstanceId,
    mode: StubProbeMode,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    use axum::Router;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::get;

    let hits = Arc::new(AtomicUsize::new(0));
    let state = (expected_id, mode, hits.clone());
    let app =
        Router::new()
            .route(
                "/client/v4/accounts/{id}",
                get(
                    |State((id, mode, hits)): State<(
                        InstanceId,
                        StubProbeMode,
                        Arc<AtomicUsize>,
                    )>| async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        match mode {
                            StubProbeMode::AccountStatus500 => {
                                (StatusCode::INTERNAL_SERVER_ERROR, "boom".to_owned())
                                    .into_response()
                            }
                            StubProbeMode::AccountBadJson => {
                                (StatusCode::OK, "{invalid".to_owned()).into_response()
                            }
                            StubProbeMode::AccountSuccessFalse => (
                                StatusCode::OK,
                                serde_json::json!({ "success": false, "result": { "id": id } })
                                    .to_string(),
                            )
                                .into_response(),
                            StubProbeMode::AccountWrongId => (
                                StatusCode::OK,
                                serde_json::json!({
                                    "success": true,
                                    "result": { "id": InstanceId::generate() }
                                })
                                .to_string(),
                            )
                                .into_response(),
                            StubProbeMode::AccountOversized => {
                                (StatusCode::OK, "x".repeat(270 * 1024)).into_response()
                            }
                            _ => (
                                StatusCode::OK,
                                serde_json::json!({ "success": true, "result": { "id": id } })
                                    .to_string(),
                            )
                                .into_response(),
                        }
                    },
                ),
            )
            .route(
                "/client/v4/open-compute/capabilities",
                get(
                    |State((_, mode, hits)): State<(
                        InstanceId,
                        StubProbeMode,
                        Arc<AtomicUsize>,
                    )>| async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        match mode {
                            StubProbeMode::CapsBadJson => {
                                (StatusCode::OK, "not-json".to_owned()).into_response()
                            }
                            StubProbeMode::CapsSuccessFalse => (
                                StatusCode::OK,
                                serde_json::json!({
                                    "success": false,
                                    "result": { "cf_version": "2026.1.0" }
                                })
                                .to_string(),
                            )
                                .into_response(),
                            StubProbeMode::CapsInvalidSemver => (
                                StatusCode::OK,
                                serde_json::json!({
                                    "success": true,
                                    "result": { "cf_version": "not-semver" }
                                })
                                .to_string(),
                            )
                                .into_response(),
                            StubProbeMode::CapsTooLongVersion => (
                                StatusCode::OK,
                                serde_json::json!({
                                    "success": true,
                                    "result": { "cf_version": format!("1.0.0-{}", "a".repeat(130)) }
                                })
                                .to_string(),
                            )
                                .into_response(),
                            _ => (
                                StatusCode::OK,
                                serde_json::json!({
                                    "success": true,
                                    "result": { "cf_version": "2026.1.0" }
                                })
                                .to_string(),
                            )
                                .into_response(),
                        }
                    },
                ),
            )
            .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/client/v4"), hits, handle)
}

#[tokio::test]
async fn wait_until_ready_handles_shutdown_exit_and_deadline_immediately() {
    let id = InstanceId::generate();
    let routes = SharedRoutes::new(None, 1024);
    let token = SecretString::new("tok");

    let (tx, mut rx) = watch::channel(true);
    let (_ftx, mut frx) = watch::channel(false);
    assert_eq!(
        wait_until_ready(
            &routes,
            id,
            "http://127.0.0.1:1/client/v4",
            &token,
            &mut rx,
            &mut frx,
            Duration::from_secs(1),
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::PlatformUnavailable
    );
    drop(tx);

    let (_tx2, mut rx2) = watch::channel(false);
    let (_ftx2, mut frx2) = watch::channel(true);
    assert_eq!(
        wait_until_ready(
            &routes,
            id,
            "http://127.0.0.1:1/client/v4",
            &token,
            &mut rx2,
            &mut frx2,
            Duration::from_secs(1),
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::RuntimeUnavailable
    );

    let (_tx3, mut rx3) = watch::channel(false);
    let (_ftx3, mut frx3) = watch::channel(false);
    assert_eq!(
        wait_until_ready(
            &routes,
            id,
            "http://127.0.0.1:1/client/v4",
            &token,
            &mut rx3,
            &mut frx3,
            Duration::ZERO,
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::RuntimeUnavailable
    );

    // Trigger shutdown while sleeping inside select!.
    let (tx4, mut rx4) = watch::channel(false);
    let (_ftx4, mut frx4) = watch::channel(false);
    let trigger = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = tx4.send(true);
    });
    assert_eq!(
        wait_until_ready(
            &routes,
            id,
            "http://127.0.0.1:1/client/v4",
            &token,
            &mut rx4,
            &mut frx4,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::PlatformUnavailable
    );
    trigger.await.unwrap();

    // Trigger instance_failed while sleeping inside select!.
    let (_tx5, mut rx5) = watch::channel(false);
    let (ftx5, mut frx5) = watch::channel(false);
    let trigger_fail = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = ftx5.send(true);
    });
    assert_eq!(
        wait_until_ready(
            &routes,
            id,
            "http://127.0.0.1:1/client/v4",
            &token,
            &mut rx5,
            &mut frx5,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::RuntimeUnavailable
    );
    trigger_fail.await.unwrap();
}

#[tokio::test]
async fn wait_until_ready_probes_loopback_account_and_capabilities() {
    let id = InstanceId::generate();
    let (routes, _lease) = ready_routes_for_test(id);
    let token = SecretString::new("portable-deployer-secret");

    let (api_url, hits, server) = spawn_ready_stub(id, StubProbeMode::Ok).await;
    let (_tx, mut rx) = watch::channel(false);
    let (_ftx, mut frx) = watch::channel(false);
    wait_until_ready(
        &routes,
        id,
        &api_url,
        &token,
        &mut rx,
        &mut frx,
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert!(hits.load(Ordering::SeqCst) >= 2);
    server.abort();

    for mode in [
        StubProbeMode::AccountStatus500,
        StubProbeMode::AccountBadJson,
        StubProbeMode::AccountSuccessFalse,
        StubProbeMode::AccountWrongId,
        StubProbeMode::AccountOversized,
        StubProbeMode::CapsBadJson,
        StubProbeMode::CapsSuccessFalse,
        StubProbeMode::CapsInvalidSemver,
        StubProbeMode::CapsTooLongVersion,
    ] {
        let (url, hits, handle) = spawn_ready_stub(id, mode).await;
        let (_stx, mut srx) = watch::channel(false);
        let (_ftx, mut frx) = watch::channel(false);
        let err = wait_until_ready(
            &routes,
            id,
            &url,
            &token,
            &mut srx,
            &mut frx,
            Duration::from_millis(200),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::RuntimeUnavailable);
        assert!(hits.load(Ordering::SeqCst) >= 1);
        handle.abort();
    }

    // Closed port triggers probe_get send error path.
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed.local_addr().unwrap();
    drop(closed);
    let (_stx, mut srx) = watch::channel(false);
    let (_ftx, mut frx) = watch::channel(false);
    assert_eq!(
        wait_until_ready(
            &routes,
            id,
            &format!("http://{closed_addr}/client/v4"),
            &token,
            &mut srx,
            &mut frx,
            Duration::from_millis(200),
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::RuntimeUnavailable
    );
}

#[test]
fn emit_ready_writes_valid_json_and_rejects_oversize_or_write_error() {
    let id = InstanceId::generate();
    let mut out = Vec::new();
    emit_ready(
        &mut out,
        id,
        "http://127.0.0.1:8788/client/v4",
        "http://127.0.0.1:8788",
    )
    .unwrap();
    let line = String::from_utf8(out).unwrap();
    assert!(line.ends_with('\n'));
    let parsed: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(parsed["v"], 1);
    assert_eq!(parsed["event"], "ready");
    assert_eq!(parsed["instanceId"], id.to_string());
    assert_eq!(parsed["apiBaseUrl"], "http://127.0.0.1:8788/client/v4");
    assert_eq!(parsed["origin"], "http://127.0.0.1:8788");

    let mut oversize_out = Vec::new();
    let big_origin = format!("http://{}", "a".repeat(4100));
    assert_eq!(
        emit_ready(
            &mut oversize_out,
            id,
            "http://127.0.0.1:8788/client/v4",
            &big_origin
        )
        .unwrap_err()
        .code(),
        ErrorCode::Internal
    );

    struct FailingWriter;
    impl io::Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    assert_eq!(
        emit_ready(
            &mut FailingWriter,
            id,
            "http://127.0.0.1:8788/client/v4",
            "http://127.0.0.1:8788",
        )
        .unwrap_err()
        .code(),
        ErrorCode::Internal
    );
}

#[test]
fn stdin_watch_disabled_returns_none() {
    let (tx, _rx) = watch::channel(false);
    assert!(start_if_enabled(false, tx).unwrap().is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn stdin_watch_subprocess_helper() {
    let Ok(mode) = std::env::var("OCD_PORTABLE_STDIN_TEST_CHILD") else {
        return;
    };
    let (tx, mut rx) = watch::channel(false);
    match mode.as_str() {
        "regular_file" => {
            let err = start_if_enabled(true, tx).err().unwrap();
            assert_eq!(err.code(), ErrorCode::ConfigInvalid);
        }
        "pipe_eof" => {
            let guard = start_if_enabled(true, tx).unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while !*rx.borrow() {
                    rx.changed().await.unwrap();
                }
            })
            .await
            .unwrap();
            drop(guard);
        }
        "drop_open" => {
            let guard = start_if_enabled(true, tx).unwrap().unwrap();
            drop(guard);
            assert!(!*rx.borrow());
        }
        other => panic!("unexpected stdin test mode: {other}"),
    }
}

#[cfg(unix)]
#[test]
fn stdin_watch_subprocess_covers_regular_file_pipe_eof_and_drop_cancel() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let exe = std::env::current_exe().unwrap();
    let module = module_path!()
        .split_once("::")
        .map_or(module_path!(), |(_, rest)| rest);
    let helper_name = format!("{module}::stdin_watch_subprocess_helper");

    // 1. Regular file stdin is rejected.
    let temp = short_tempdir();
    let reg_path = temp.path().join("stdin.txt");
    fs::write(&reg_path, b"not-a-pipe").unwrap();
    let reg_file = fs::File::open(&reg_path).unwrap();
    let status = Command::new(&exe)
        .args(["--exact", &helper_name, "--nocapture"])
        .env("OCD_PORTABLE_STDIN_TEST_CHILD", "regular_file")
        .stdin(Stdio::from(reg_file))
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "regular_file child failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );

    // 2. Pipe EOF triggers shutdown_tx after draining data.
    let mut child = Command::new(&exe)
        .args(["--exact", &helper_name, "--nocapture"])
        .env("OCD_PORTABLE_STDIN_TEST_CHILD", "pipe_eof")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"keepalive\n").unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "pipe_eof child failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // 3. Dropping StdinWatchGuard cancels cleanly while write end stays open.
    let mut child_open = Command::new(&exe)
        .args(["--exact", &helper_name, "--nocapture"])
        .env("OCD_PORTABLE_STDIN_TEST_CHILD", "drop_open")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _held_stdin = child_open.stdin.take().unwrap();
    let output_open = child_open.wait_with_output().unwrap();
    drop(_held_stdin);
    assert!(
        output_open.status.success(),
        "drop_open child failed: {}",
        String::from_utf8_lossy(&output_open.stderr)
    );
}

#[test]
fn format_origin_handles_ipv4_and_ipv6_loopback() {
    assert_eq!(
        format_origin(validate_listen("127.0.0.1:8787").unwrap()),
        "http://127.0.0.1:8787"
    );
    assert_eq!(
        format_origin(validate_listen("[::1]:8788").unwrap()),
        "http://[::1]:8788"
    );
}

#[tokio::test]
async fn flatten_instance_result_maps_ok_err_and_panic_join_error() {
    assert!(flatten_instance_result(Ok(Ok(()))).is_ok());
    assert_eq!(
        flatten_instance_result(Ok(Err(PlatformError::new(ErrorCode::ConfigInvalid, "bad"))))
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );
    let panicked = tokio::spawn(async {
        panic!("portable test panic");
    })
    .await;
    assert_eq!(
        flatten_instance_result(panicked).unwrap_err().code(),
        ErrorCode::RuntimeUnavailable
    );
}

#[tokio::test]
async fn spawn_stop_signal_watcher_can_be_aborted_cleanly() {
    let (tx, rx) = watch::channel(false);
    let handle = spawn_stop_signal_watcher(tx);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!*rx.borrow());
    handle.abort();
    assert!(handle.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn run_portable_rejects_invalid_listen_and_relative_data_dir_early() {
    let mut stdout = Vec::new();
    let err = run_portable(
        PortableArgs {
            data_dir: Path::new(if cfg!(windows) {
                r"C:\tmp\portable-invalid"
            } else {
                "/tmp/portable-invalid"
            })
            .to_path_buf(),
            listen: "0.0.0.0:8788".to_owned(),
            lifetime_stdin: false,
        },
        &mut stdout,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ConfigInvalid);
    assert!(stdout.is_empty());

    let (_tx, rx) = watch::channel(false);
    let rel_err = run_portable_with_shutdown(
        PortableArgs {
            data_dir: Path::new("relative/portable").to_path_buf(),
            listen: "127.0.0.1:0".to_owned(),
            lifetime_stdin: false,
        },
        validate_listen("127.0.0.1:0").unwrap(),
        &mut stdout,
        rx,
    )
    .await
    .unwrap_err();
    assert_eq!(rel_err.code(), ErrorCode::ConfigPathInvalid);
}
