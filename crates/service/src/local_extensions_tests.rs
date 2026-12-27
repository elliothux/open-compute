use super::*;
use std::fs;

fn write_executable_stub(path: &Path, marker: &[u8]) {
    #[cfg(unix)]
    {
        fs::write(path, marker).unwrap();
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(path, permissions).unwrap();
    }
    #[cfg(windows)]
    {
        let mut bytes = vec![0u8; 0x86];
        bytes[0..2].copy_from_slice(b"MZ");
        bytes[60..64].copy_from_slice(&0x80u32.to_le_bytes());
        bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
        bytes[0x84..0x86].copy_from_slice(&PE_MACHINE_AMD64.to_le_bytes());
        bytes.extend_from_slice(marker);
        fs::write(path, bytes).unwrap();
        open_compute_host::set_private_file_permissions(path).unwrap();
    }
}

fn sha256_hex(path: &Path) -> String {
    let file = File::open(path).unwrap();
    hex::encode(sha256_file_raw(&file).unwrap())
}

fn base_private_http() -> PrivateHttpServiceConfig {
    PrivateHttpServiceConfig {
        scheme: "http".to_owned(),
        host: "127.0.0.1".to_owned(),
        port: 8080,
        path_prefixes: vec!["/v1/".to_owned()],
        methods: ["GET".to_owned()].into_iter().collect(),
        credential_header: None,
        credential: None,
        allow: Vec::new(),
    }
}

fn write_private_secret(path: &Path, contents: &[u8]) {
    fs::write(path, contents).unwrap();
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    #[cfg(windows)]
    open_compute_host::set_private_file_permissions(path).unwrap();
}

#[test]
fn multi_platform_loads_host_and_other_targets_and_rejects_invalid_manifests() {
    let host = host_target_key().unwrap();
    let other = if host == "linux-x64" {
        "darwin-arm64"
    } else {
        "linux-x64"
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("ext");
    fs::create_dir_all(root.join("bin/host")).unwrap();
    fs::create_dir_all(root.join("bin/other")).unwrap();
    fs::write(root.join("facade.js"), "export default {};").unwrap();
    let host_bin = root.join("bin/host/provider");
    let other_bin = root.join("bin/other/provider");
    write_executable_stub(&host_bin, b"host-provider");
    fs::write(&other_bin, b"other-provider").unwrap();
    let host_sha = sha256_hex(&host_bin);
    let other_sha = sha256_hex(&other_bin);

    let config = LocalExtensionConfig { path: root.clone() };
    let write_manifest = |body: String| fs::write(root.join("extension.toml"), body).unwrap();

    // Valid multi-platform manifest with host + non-host targets in subdirectories.
    write_manifest(format!(
        "[worker]\nmain = 'facade.js'\n[native.targets.{host}]\nexecutable = 'bin/host/provider'\nsha256 = '{host_sha}'\n[native.targets.{other}]\nexecutable = 'bin/other/provider'\nsha256 = '{other_sha}'\n"
    ));
    let registry = LocalExtensionRegistry::load(
        &BTreeMap::from([("ext".to_owned(), config.clone())]),
        &BTreeMap::new(),
    )
    .unwrap();
    let loaded = registry.get("ext").unwrap();
    assert_eq!(loaded.main_module, "facade.js");
    assert_eq!(loaded.policy_revision.len(), 64);
    assert_eq!(registry.native_names().collect::<Vec<_>>(), ["ext"]);

    // Empty targets table.
    write_manifest("[worker]\nmain = 'facade.js'\n[native]\ntargets = {}\n".to_owned());
    assert_eq!(
        load_one(&config).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );

    // Invalid target key (empty and disallowed character).
    for bad_key in ["", "bad.key"] {
        write_manifest(format!(
            "[worker]\nmain = 'facade.js'\n[native.targets.'{bad_key}']\nexecutable = 'bin/host/provider'\nsha256 = '{host_sha}'\n"
        ));
        assert_eq!(
            load_one(&config).unwrap_err().code(),
            ErrorCode::ConfigInvalid
        );
    }

    // Duplicate case-insensitive target key.
    let host_upper = host.to_ascii_uppercase();
    write_manifest(format!(
        "[worker]\nmain = 'facade.js'\n[native.targets.{host}]\nexecutable = 'bin/host/provider'\nsha256 = '{host_sha}'\n[native.targets.{host_upper}]\nexecutable = 'bin/other/provider'\nsha256 = '{other_sha}'\n"
    ));
    assert_eq!(
        load_one(&config).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );

    // Duplicate case-insensitive path across targets.
    write_manifest(format!(
        "[worker]\nmain = 'facade.js'\n[native.targets.{host}]\nexecutable = 'bin/host/provider'\nsha256 = '{host_sha}'\n[native.targets.{other}]\nexecutable = 'BIN/host/provider'\nsha256 = '{host_sha}'\n"
    ));
    assert_eq!(
        load_one(&config).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );

    // Target colliding with worker facade path.
    let facade_sha = sha256_hex(&root.join("facade.js"));
    write_manifest(format!(
        "[worker]\nmain = 'facade.js'\n[native.targets.{other}]\nexecutable = 'FACADE.JS'\nsha256 = '{facade_sha}'\n"
    ));
    assert_eq!(
        load_one(&config).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );

    // SHA-256 mismatch.
    write_manifest(format!(
        "[worker]\nmain = 'facade.js'\n[native.targets.{host}]\nexecutable = 'bin/host/provider'\nsha256 = '{}'\n",
        "0".repeat(64)
    ));
    assert_eq!(
        load_one(&config).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );

    // Missing host target (only non-host target listed).
    write_manifest(format!(
        "[worker]\nmain = 'facade.js'\n[native.targets.{other}]\nexecutable = 'bin/other/provider'\nsha256 = '{other_sha}'\n"
    ));
    assert_eq!(
        load_one(&config).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );
}

#[test]
fn registry_load_and_private_http_reject_invalid_inputs() {
    let temp = tempfile::tempdir().unwrap();
    let missing_ext = LocalExtensionConfig {
        path: temp.path().join("does-not-exist"),
    };
    assert_eq!(
        LocalExtensionRegistry::load(
            &BTreeMap::from([("ext".to_owned(), missing_ext)]),
            &BTreeMap::new(),
        )
        .unwrap_err()
        .code(),
        ErrorCode::ConfigInvalid
    );

    let mut bad_host = base_private_http();
    bad_host.host = "203.0.113.10".to_owned();
    assert_eq!(
        LocalExtensionRegistry::load(
            &BTreeMap::new(),
            &BTreeMap::from([("svc".to_owned(), bad_host)]),
        )
        .unwrap_err()
        .code(),
        ErrorCode::ConfigInvalid
    );

    let secret = temp.path().join("secret");
    write_private_secret(&secret, b"valid-token\n");
    let mut bad_header = base_private_http();
    bad_header.credential_header = Some("bad header".to_owned());
    bad_header.credential = Some(open_compute_core::SecretReference {
        env: None,
        file: Some(secret.clone()),
    });
    assert_eq!(
        load_private_http(&bad_header, &crate::config_load::InstanceEnv::empty())
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );

    let mut missing_secret = base_private_http();
    missing_secret.credential_header = Some("x-api-key".to_owned());
    missing_secret.credential = Some(open_compute_core::SecretReference {
        env: None,
        file: Some(temp.path().join("missing-secret")),
    });
    assert!(load_private_http(&missing_secret, &crate::config_load::InstanceEnv::empty()).is_err());

    let bad_value_secret = temp.path().join("bad-value-secret");
    write_private_secret(&bad_value_secret, b"abc\x07def\n");
    let mut bad_value = base_private_http();
    bad_value.credential_header = Some("x-api-key".to_owned());
    bad_value.credential = Some(open_compute_core::SecretReference {
        env: None,
        file: Some(bad_value_secret),
    });
    assert_eq!(
        load_private_http(&bad_value, &crate::config_load::InstanceEnv::empty())
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );
}

#[test]
fn manifest_and_file_open_edge_cases() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("ext");
    fs::create_dir_all(root.join("subdir/nested")).unwrap();
    let config = LocalExtensionConfig { path: root.clone() };

    // Missing extension.toml.
    assert_eq!(
        load_one(&config).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );

    // Oversized extension.toml.
    fs::write(
        root.join("extension.toml"),
        vec![b'a'; (MAX_MANIFEST_BYTES as usize) + 1],
    )
    .unwrap();
    assert_eq!(
        load_one(&config).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );

    let ext_root = open_extension_root(&root).unwrap();
    let nested = root.join("subdir/nested/file.txt");
    fs::write(&nested, b"0123456789").unwrap();
    let opened = open_file(&ext_root, Path::new("subdir/nested/file.txt")).unwrap();
    assert_eq!(
        read_bounded(opened, 4).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );

    #[cfg(unix)]
    {
        assert_eq!(
            open_file(&ext_root, Path::new("../escape"))
                .unwrap_err()
                .code(),
            ErrorCode::ConfigInvalid
        );
        assert_eq!(
            open_file(&ext_root, Path::new("subdir"))
                .unwrap_err()
                .code(),
            ErrorCode::ConfigInvalid
        );
        assert_eq!(
            open_file(&ext_root, Path::new("")).unwrap_err().code(),
            ErrorCode::ConfigInvalid
        );
    }
}
