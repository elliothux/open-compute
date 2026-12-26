use super::*;
use std::os::unix::fs::PermissionsExt;

fn write_mode(path: &Path, bytes: &[u8], mode: u32) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[tokio::test]
async fn compiled_cache_private_helpers_cover_success_cleanup_and_wait_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let digest = "ab".repeat(32);
    let path = tmp.path().join(format!("config.{digest}.bin"));
    let bytes = b"compiled config";

    assert!(try_reuse_or_clear_cache(&path, &digest).unwrap().is_none());
    let compiled = CompiledConfig::from_bytes_for_test(tmp.path(), &digest, bytes).unwrap();
    let expected = hex_sha256(&Sha256::digest(bytes).into());
    assert_eq!(validate_cache_entry(&path, &digest).unwrap(), expected);
    assert_eq!(wait_reuse_winner(&path, &digest).await.unwrap(), expected);
    assert_eq!(compiled.read_bytes().unwrap(), bytes);

    let forged = CompiledConfig {
        ingress_socket: tmp.path().join("ingress.sock"),
        role: ConfigRole::Runtime,
        digest: digest.clone(),
        path: path.clone(),
        content_sha256: "00".repeat(32),
    };
    assert_eq!(
        forged.open().unwrap_err().code(),
        ErrorCode::CacheEntryCorrupt
    );

    fs::write(sidecar_path(&path), b"corrupt").unwrap();
    fs::set_permissions(sidecar_path(&path), fs::Permissions::from_mode(FILE_MODE)).unwrap();
    assert!(try_reuse_or_clear_cache(&path, &digest).unwrap().is_none());
    assert!(!path.exists());
    assert!(!sidecar_path(&path).exists());

    let missing = tmp.path().join("missing.bin");
    assert_eq!(
        wait_reuse_winner(&missing, &digest)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::PathInvalid
    );
}

#[test]
fn compiled_cache_validation_rejects_every_file_and_sidecar_shape() {
    let tmp = tempfile::tempdir().unwrap();
    let digest = "cd".repeat(32);
    let content = b"binary config";
    let content_hash = hex_sha256(&Sha256::digest(content).into());

    let directory = tmp.path().join("directory");
    fs::create_dir(&directory).unwrap();
    assert!(open_and_hash_compiled(&directory).is_err());

    let empty = tmp.path().join("empty.bin");
    write_mode(&empty, b"", FILE_MODE);
    assert_eq!(
        open_and_hash_compiled(&empty).unwrap_err().code(),
        ErrorCode::CacheEntryCorrupt
    );
    let oversized = tmp.path().join("oversized.bin");
    let file = File::create(&oversized).unwrap();
    file.set_len((MAX_COMPILED_BYTES + 1) as u64).unwrap();
    fs::set_permissions(&oversized, fs::Permissions::from_mode(FILE_MODE)).unwrap();
    assert_eq!(
        open_and_hash_compiled(&oversized).unwrap_err().code(),
        ErrorCode::CacheEntryCorrupt
    );

    let path = tmp.path().join("valid.bin");
    write_mode(&path, content, FILE_MODE);
    let sidecar = sidecar_path(&path);
    fs::create_dir(&sidecar).unwrap();
    assert!(validate_sidecar_for(&path, &digest, &content_hash).is_err());
    fs::remove_dir(&sidecar).unwrap();

    for (body, mode) in [
        (Vec::new(), FILE_MODE),
        (vec![b'x'; 257], FILE_MODE),
        (vec![0xff, 0xfe], FILE_MODE),
        (
            format!("{}\n{}\n", "ef".repeat(32), content_hash).into_bytes(),
            FILE_MODE,
        ),
        (
            format!("{digest}\n{}\n", "00".repeat(32)).into_bytes(),
            FILE_MODE,
        ),
    ] {
        write_mode(&sidecar, &body, mode);
        assert_eq!(
            validate_sidecar_for(&path, &digest, &content_hash)
                .unwrap_err()
                .code(),
            ErrorCode::CacheEntryCorrupt
        );
        fs::remove_file(&sidecar).unwrap();
    }

    write_sidecar(&path, &digest, content).unwrap();
    assert!(validate_sidecar_for(&path, &digest, &content_hash).is_ok());
    assert_eq!(sidecar_path(&path).extension().unwrap(), "digest");
}

const FAKE_VERSION: &str = "workerd 2026-08-30";

fn test_host_target() -> (&'static str, &'static str) {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => ("darwin-arm64", "workerd-darwin-arm64.gz"),
        ("macos", "x86_64") => ("darwin-x64", "workerd-darwin-64.gz"),
        ("linux", "x86_64") => ("linux-x64", "workerd-linux-64.gz"),
        ("linux", "aarch64") => ("linux-arm64", "workerd-linux-arm64.gz"),
        other => panic!("unsupported test host {other:?}"),
    }
}

async fn write_fake_runtime(dir: &Path, compile_body: &str) -> (PathBuf, VerifiedRuntime) {
    let bin = dir.join("workerd");
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\n  echo '{FAKE_VERSION}'\n  exit 0\nfi\n{compile_body}\n"
    );
    write_mode(&bin, script.as_bytes(), 0o755);
    let binary_sha = hex_sha256(&Sha256::digest(fs::read(&bin).unwrap()).into());
    let (target, archive) = test_host_target();
    let lock = format!(
        r#"{{
  "schemaVersion": 4,
  "release": "v1.20260830.1",
  "revision": "e9dda5963aba7ee4323960db795690ec78fec118",
  "expectedVersionOutput": "{FAKE_VERSION}",
  "systemCompatibilityDate": "2026-09-08",
  "systemCompatibilityFlags": ["experimental", "service_binding_extra_handlers"],
  "binaryMaximumCompatibilityDate": "2026-09-25",
  "compatibilityCatalog": {{
    "schemaVersion": 1,
    "sha256": "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
  }},
  "processFlags": ["--experimental"],
  "pyodideBundle": {{
    "version": "314.0.6_2026-08-17_2",
    "fileName": "pyodide_314.0.6_2026-08-17_2.capnp.bin",
    "archiveName": "pyodide_314.0.6_2026-08-17_2.capnp.bin.gz",
    "archiveSha256": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
    "bundleSha256": "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"
  }},
  "source": {{
    "repository": "https://github.com/elliothux/workerd",
    "upstreamBase": "dd8133e9b9656fb39f1434247a80aa7a249ee204",
    "buildInputs": {{ "bazel": "9.2.0", "target": "//src/workerd/server:workerd", "mode": "opt", "strip": "always", "macosExecRustStrip": "none" }}
  }},
  "workersTypes": {{
    "version": "5.20260830.1",
    "gitHead": "e9dda5963aba7ee4323960db795690ec78fec118",
    "packageSha256": "d3d7a80d3b27e53116e34736ec1945eb359f53a1000df37b205c4cb59ce29a8e",
    "astSha256": "a00b4783854c9028158f776d605790d9a3e17e6a97f4d255beb70035c59c40dd"
  }},
  "workersSdk": {{
    "revision": "f8085545bcaa2c639f171c25e4424685036a0e10",
    "cfVersion": "1.0.0-beta.12",
    "vitePluginVersion": "1.54.2"
  }},
  "targets": {{
    "{target}": {{
      "archiveName": "{archive}",
      "archiveUrl": "https://github.com/elliothux/workerd/releases/download/v1.20260830.1/{archive}",
      "archiveSha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      "binarySha256": "{binary_sha}"
    }}
  }}
}}"#
    );
    let lock_path = dir.join("workerd.lock.json");
    fs::write(&lock_path, lock).unwrap();
    let runtime = crate::verify::verify_runtime_binary(
        &lock_path,
        &bin,
        Duration::from_secs(5),
        &Redactor::new(),
    )
    .await
    .unwrap();
    (lock_path, runtime)
}

#[test]
fn cleanup_interrupted_compile_state_skips_non_utf8_and_cleans_staging() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime_dir = tmp.path().join("runtime");
    create_dir_secure(&runtime_dir).unwrap();

    #[cfg(target_os = "linux")]
    let non_utf8 = {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let path = runtime_dir.join(OsStr::from_bytes(b"\xff\xfe"));
        fs::write(&path, b"keep").unwrap();
        path
    };

    let keep = runtime_dir.join("config.keep.bin");
    fs::write(&keep, b"keep").unwrap();

    let digest = "ab".repeat(32);
    let id1 = uuid::Uuid::now_v7();
    let id2 = uuid::Uuid::now_v7();
    let id3 = uuid::Uuid::now_v7();
    let compile_dir = runtime_dir.join(format!(".compile.{digest}.{id1}"));
    let partial_dir = runtime_dir.join(format!(".partial.{digest}.{id2}"));
    let partial_file = runtime_dir.join(format!(".partial.{id3}"));
    create_dir_secure(&compile_dir).unwrap();
    create_dir_secure(&partial_dir).unwrap();
    write_mode(&partial_file, b"partial", FILE_MODE);

    cleanup_interrupted_compile_state(&runtime_dir).unwrap();
    #[cfg(target_os = "linux")]
    assert!(non_utf8.exists());
    assert!(keep.exists());
    assert!(!compile_dir.exists());
    assert!(!partial_dir.exists());
    assert!(!partial_file.exists());
}

#[test]
fn cleanup_interrupted_compile_state_reports_unremovable_workdir() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime_dir = tmp.path().join("runtime");
    create_dir_secure(&runtime_dir).unwrap();

    // Skip cleanly when running as root or with CAP_DAC_OVERRIDE.
    let probe = tmp.path().join("probe");
    create_dir_secure(&probe).unwrap();
    let probe_child = probe.join("child");
    fs::write(&probe_child, b"x").unwrap();
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o500)).unwrap();
    let bypassed = fs::remove_file(&probe_child).is_ok();
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o700)).unwrap();
    if bypassed {
        return;
    }

    let digest = "cd".repeat(32);
    let workdir = runtime_dir.join(format!(".compile.{digest}.{}", uuid::Uuid::now_v7()));
    create_dir_secure(&workdir).unwrap();
    fs::write(workdir.join("child"), b"x").unwrap();
    fs::set_permissions(&workdir, fs::Permissions::from_mode(0o500)).unwrap();

    let err = cleanup_interrupted_compile_state(&runtime_dir).unwrap_err();
    fs::set_permissions(&workdir, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(err.code(), ErrorCode::ConfigCompileFailed);
}

#[tokio::test]
async fn compile_static_config_rejects_mismatched_lock_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let (_lock_path, runtime) = write_fake_runtime(tmp.path(), "printf 'ok'").await;
    let assets = tmp.path().join("assets");
    let data = tmp.path().join("data");
    create_dir_secure(&assets).unwrap();
    create_dir_secure(&data).unwrap();
    let wrong_lock = tmp.path().join("wrong.lock.json");
    write_mode(&wrong_lock, b"{}", FILE_MODE);

    let platform = PlatformReleaseMeta {
        version: "0.1.0-test".into(),
    };
    let redactor = Redactor::new();
    let err = compile_static_config(CompileRequest {
        role: ConfigRole::Runtime,
        runtime: &runtime,
        lock_path: &wrong_lock,
        assets_dir: &assets,
        runtime_data_dir: &data,
        platform: &platform,
        ingress_socket: Path::new("/tmp/oc-runtime.sock"),
        durable_objects: DurableObjectsConfig::default(),
        container_provider: None,
        deadline: Duration::from_secs(5),
        redactor: &redactor,
    })
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::RuntimeInvalid);
}

#[tokio::test]
async fn compile_into_covers_worker_dir_non_utf8_empty_output_and_rename_race() {
    let tmp = tempfile::tempdir().unwrap();
    let empty_dir = tmp.path().join("empty_rt");
    create_dir_secure(&empty_dir).unwrap();
    let (lock_path, empty_runtime) = write_fake_runtime(&empty_dir, "exit 0").await;

    let ok_dir = tmp.path().join("ok_rt");
    create_dir_secure(&ok_dir).unwrap();
    let (ok_lock_path, ok_runtime) = write_fake_runtime(&ok_dir, "printf 'compiled'").await;

    let assets = tmp.path().join("assets");
    let data = tmp.path().join("data");
    create_dir_secure(&assets).unwrap();
    create_dir_secure(&data).unwrap();
    let platform = PlatformReleaseMeta {
        version: "0.1.0-test".into(),
    };
    let redactor = Redactor::new();
    let digest = "ef".repeat(32);
    let dest = data.join(format!("config.{digest}.bin"));

    let empty_req = CompileRequest {
        role: ConfigRole::Runtime,
        runtime: &empty_runtime,
        lock_path: &lock_path,
        assets_dir: &assets,
        runtime_data_dir: &data,
        platform: &platform,
        ingress_socket: Path::new("/tmp/oc-runtime.sock"),
        durable_objects: DurableObjectsConfig::default(),
        container_provider: None,
        deadline: Duration::from_secs(5),
        redactor: &redactor,
    };

    // 1. Worker copy parent directory conflict (file where directory is required).
    let blocked_work = tmp.path().join("blocked_work");
    create_dir_secure(&blocked_work).unwrap();
    fs::write(blocked_work.join("sub"), b"file").unwrap();
    let err = compile_into(
        &blocked_work,
        &dest,
        &digest,
        "const config = {};",
        &[("sub/worker.js".into(), b"export default {};".to_vec())],
        &empty_req,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ConfigCompileFailed);

    // 2. Non-UTF-8 generated config path (Linux allows raw non-UTF-8 filenames).
    #[cfg(target_os = "linux")]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let bad_work = tmp.path().join(OsStr::from_bytes(b"bad-\xff"));
        create_dir_secure(&bad_work).unwrap();
        let err = compile_into(
            &bad_work,
            &dest,
            &digest,
            "const config = {};",
            &[],
            &empty_req,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::ConfigCompileFailed);
    }

    // 3. Empty compiled config output.
    let empty_work = tmp.path().join("empty_work");
    create_dir_secure(&empty_work).unwrap();
    let err = compile_into(
        &empty_work,
        &dest,
        &digest,
        "const config = {};",
        &[],
        &empty_req,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::CacheEntryCorrupt);

    // 4. rename_noreplace loser path via dangling symlink (dest.exists() is false, rename fails).
    let ok_req = CompileRequest {
        runtime: &ok_runtime,
        lock_path: &ok_lock_path,
        ..empty_req
    };
    let race_work = tmp.path().join("race_work");
    create_dir_secure(&race_work).unwrap();
    let dangling_dest = data.join(format!("config.{}.bin", "11".repeat(32)));
    std::os::unix::fs::symlink(data.join("missing-target"), &dangling_dest).unwrap();
    let err = compile_into(
        &race_work,
        &dangling_dest,
        &"11".repeat(32),
        "const config = {};",
        &[],
        &ok_req,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::PathInvalid);
}
