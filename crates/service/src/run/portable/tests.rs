use super::config::{render_portable_config_toml, validate_portable_config};
use super::root::{
    PORTABLE_METADATA_FILE, PORTABLE_SCHEMA_VERSION, PortableMetadata, PortablePhase, RootState,
    cleanup_ephemeral_run_files, ensure_root_exists_private, inspect_root_contents, preflight_root,
    prepare_locked_root, validate_listen,
};
use crate::cli::{Command, execute, parse_from};
use crate::config_load::load_platform_config_from;
use open_compute_core::{ErrorCode, InstanceId};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::process::ExitCode;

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
        preflight_root(std::path::Path::new("relative/dir"))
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

    let first = prepare_locked_root(&root).unwrap();
    let id1 = first.instance_id;
    let token1 = first.deployer_token.expose().to_owned();
    assert!(root.join("portable.json").is_file());
    assert!(root.join("compute.toml").is_file());
    assert!(root.join("data/control.sqlite").is_file());
    assert!(root.join("run/keys/admin.token").is_file());
    assert!(root.join("run/keys/deployer.token").is_file());
    assert!(root.join("run/keys/read-only.token").is_file());
    assert!(!root.join("ocd.toml").exists());

    // Simulate clean stop deleting ephemeral tokens.
    cleanup_ephemeral_run_files(&root);
    assert!(!root.join("run/keys/deployer.token").exists());

    // Reopen preserves instance ID and rotates fresh distinct tokens.
    let second = prepare_locked_root(&root).unwrap();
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
    let prepared = prepare_locked_root(&root).unwrap();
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

    // Ensure missing control.sqlite on an initialized root refuses re-init.
    let meta = serde_json::to_vec_pretty(&PortableMetadata {
        schema_version: PORTABLE_SCHEMA_VERSION,
        phase: PortablePhase::Initialized,
        instance_id: Some(InstanceId::generate().to_string()),
    })
    .unwrap();
    fs::write(root.join(PORTABLE_METADATA_FILE), meta).unwrap();
    assert_eq!(
        prepare_locked_root(&root).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );
}
