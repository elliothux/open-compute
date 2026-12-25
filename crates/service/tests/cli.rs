//! Subprocess CLI shape tests for `ocd`.

mod common;

use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};
use tempfile::TempDir;

#[test]
fn help_subcommands() {
    let bin = env!("CARGO_BIN_EXE_ocd");
    for args in [
        vec!["--help"],
        vec!["config", "check", "--help"],
        vec!["doctor", "--help"],
        vec!["config", "init", "--help"],
        vec!["docs", "--help"],
        vec!["licenses", "--help"],
        vec!["worker", "bundle", "--help"],
    ] {
        let out = Command::new(bin).args(&args).output().expect("run");
        assert!(out.status.success(), "{args:?} {:?}", out.status);
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("Usage"));
    }
}

#[test]
fn worker_bundle_reads_stdin_without_loading_platform_configuration() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ocd"))
        .args(["worker", "bundle"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            br#"{
        "schemaVersion": 1,
        "mainModule": "worker.js",
        "modules": [{"name":"worker.js","type":"esModule","bytesBase64":"ZXhwb3J0IGRlZmF1bHQge307"}]
    }"#,
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bundle = open_compute_workers::CanonicalBundle::parse(
        output.stdout,
        open_compute_workers::BundleLimits::default(),
    )
    .unwrap();
    assert_eq!(bundle.manifest().main_module, "worker.js");
    assert!(output.stderr.is_empty());
}

#[test]
fn missing_and_relative_config_exit_codes_do_not_echo_secrets() {
    let bin = env!("CARGO_BIN_EXE_ocd");
    let rel = Command::new(bin)
        .args(["config", "check", "--config", "relative.toml"])
        .output()
        .unwrap();
    assert_eq!(rel.status.code(), Some(3));
    let err = String::from_utf8_lossy(&rel.stderr);
    assert!(err.contains("CONFIG_PATH_INVALID"));
    assert!(!err.contains("AKIA"));
    assert!(!String::from_utf8_lossy(&rel.stdout).contains("AKIA"));

    let missing_path = std::env::temp_dir().join("open-compute-missing-config.toml");
    let missing = Command::new(bin)
        .args(["config", "check", "--config"])
        .arg(&missing_path)
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(3));
}

#[test]
fn config_check_json_is_deterministic_and_secret_free() {
    let bin = env!("CARGO_BIN_EXE_ocd");
    let dir = TempDir::new().unwrap();
    let data = dir.path().join("data");
    fs::create_dir_all(&data).unwrap();
    common::set_private_dir(&data);
    let cfg = dir.path().join("config.toml");
    fs::write(
        &cfg,
        format!(
            r#"
[auth]
[data]
path = {data}
master_key_file = {key}
[storage]
backend = "s3"
endpoint = "http://127.0.0.1:9"
region = "auto"
bucket = "open-compute"
force_path_style = true
access_key_id_env = "S3_ACCESS_KEY_ID"
secret_access_key_env = "S3_SECRET_ACCESS_KEY"
prefix = "system/"
[runtime]
"#,
            data = common::toml_path(&data),
            key = common::toml_path(&dir.path().join("master.key")),
        ),
    )
    .unwrap();
    let a = Command::new(bin)
        .args([
            "config",
            "check",
            "--config",
            cfg.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    let b = Command::new(bin)
        .args([
            "config",
            "check",
            "--config",
            cfg.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        a.status.success(),
        "config check failed with {:?}: {}",
        a.status.code(),
        String::from_utf8_lossy(&a.stderr)
    );
    assert!(
        b.status.success(),
        "second config check failed with {:?}: {}",
        b.status.code(),
        String::from_utf8_lossy(&b.stderr)
    );
    assert_eq!(a.stdout, b.stdout);
    let text = String::from_utf8_lossy(&a.stdout);
    assert!(text.contains("\"schema_version\":1") || text.contains("\"schema_version\": 1"));
    assert!(!text.contains("AKIA"));
    assert!(!String::from_utf8_lossy(&a.stderr).contains("wJalr"));
}

fn offline_command(dir: &TempDir, binary: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(binary);
    command
        .current_dir(dir.path())
        .env_clear()
        .env("PATH", "")
        .env("HOME", dir.path())
        .env("OPEN_COMPUTE_TEST_OCD_ROOT", dir.path().join("registry"))
        .arg("--no-update-check");
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    command
}

#[test]
fn config_check_rejects_non_regular_oversized_and_symlink_inputs() {
    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join("directory.toml")).unwrap();
    let large = fs::File::create(dir.path().join("large.toml")).unwrap();
    large
        .set_len(open_compute_service::config_load::MAX_CONFIG_BYTES + 1)
        .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("large.toml", dir.path().join("link.toml")).unwrap();
    #[cfg(windows)]
    let has_symlink =
        std::os::windows::fs::symlink_file("large.toml", dir.path().join("link.toml")).is_ok();
    #[cfg(unix)]
    let has_symlink = true;

    let mut cases = vec![
        ("directory.toml", "must be a regular file"),
        ("large.toml", "exceeds the conservative size limit"),
    ];
    if has_symlink {
        cases.push(("link.toml", "must not be a symlink"));
    }
    for (config, diagnostic) in cases {
        let output = offline_command(&dir, env!("CARGO_BIN_EXE_ocd"))
            .args(["config", "check", "--config", config])
            .output()
            .unwrap();
        let error = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(3), "{config}: {error}");
        assert!(error.starts_with("CONFIG_PATH_INVALID:"), "{error}");
        assert!(error.contains(diagnostic), "{error}");
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn offline_cli_dispatch_rejects_incompatible_selectors() {
    let dir = TempDir::new().unwrap();
    for (args, diagnostic) in [
        (
            vec!["__upgrade_preflight"],
            "upgrade preflight requires an explicit --config path",
        ),
        (
            vec!["--config", "unused.toml", "--system", "run"],
            "`ocd run` selects only the user or explicit system OCD scope",
        ),
        (
            vec!["--config", "unused.toml", "caddy", "version"],
            "`ocd caddy` selects only the user or explicit system OCD scope",
        ),
        (
            vec!["--config", "unused.toml", "setup"],
            "`ocd setup` does not accept --config or --instance",
        ),
        (
            vec!["--system", "instance", "add"],
            "instance add requires --config",
        ),
        (
            vec!["--config", "unused.toml", "instance", "start", "fixture"],
            "instance command selection conflicts with global --config or --instance",
        ),
    ] {
        let output = offline_command(&dir, env!("CARGO_BIN_EXE_ocd"))
            .args(&args)
            .output()
            .unwrap();
        let error = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(3), "{args:?}: {error}");
        assert!(error.starts_with("CONFIG_PATH_INVALID:"), "{error}");
        assert!(error.contains(diagnostic), "{error}");
        assert!(output.stdout.is_empty());
    }
    let remove_conflict = offline_command(&dir, env!("CARGO_BIN_EXE_ocd"))
        .args(["--config", "unused.toml", "instance", "remove", "fixture"])
        .output()
        .unwrap();
    let remove_error = String::from_utf8(remove_conflict.stderr).unwrap();
    assert_eq!(remove_conflict.status.code(), Some(2), "{remove_error}");
    assert!(
        remove_error.contains("instance remove selector conflicts with --config"),
        "{remove_error}"
    );
    assert!(remove_conflict.stdout.is_empty());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[cfg(feature = "test-support")]
#[test]
fn offline_cli_dispatch_checks_purge_and_gateway_with_temporary_registry() {
    use open_compute_service::instance_registry::{InstanceRegistry, ServiceScope};

    let dir = TempDir::new().unwrap();
    let root = common::canonicalize_local(dir.path()).unwrap();
    let config = root.join("compute.toml");
    let data = root.join("data");
    fs::create_dir(&data).unwrap();
    common::set_private_dir(&data);
    let sentinel = data.join("keep");
    fs::write(&sentinel, b"instance data").unwrap();
    let body = format!(
        "[auth]\n[data]\npath = {:?}\nmaster_key_file = {:?}\n[storage]\nbackend = \"local\"\n[public_gateway]\nbase_domain = \"compute.example.com\"\n",
        data,
        root.join("master.key"),
    );
    fs::write(&config, &body).unwrap();
    let loaded = open_compute_service::config_load::load_platform_config(&config).unwrap();
    drop(
        open_compute_storage::PlatformStorage::bootstrap(
            &loaded.config.data,
            &open_compute_core::SystemClock,
        )
        .unwrap(),
    );
    let registry =
        InstanceRegistry::with_roots(root.join("registry/system"), root.join("registry/user"));
    let scope = ServiceScope::System;
    let record = registry
        .register(&config, scope, std::time::SystemTime::now())
        .unwrap();

    let output = offline_command(&dir, env!("CARGO_BIN_EXE_ocd"))
        .args(["--system", "--config"])
        .arg(&config)
        .args(["purge", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let plan = String::from_utf8(output.stdout).unwrap();
    assert!(plan.contains("PURGE_PLAN"));
    assert!(plan.contains(&record.instance_id));
    assert!(plan.ends_with("PURGE_DRY_RUN_OK instances=1\n"));
    for (selector, diagnostic) in [
        (
            ["--config", config.to_str().unwrap()],
            "OCD registry is unavailable",
        ),
        (
            ["--instance", record.instance_id.as_str()],
            "shared gateway settings are not configured",
        ),
    ] {
        let output = offline_command(&dir, env!("CARGO_BIN_EXE_ocd"))
            .arg("--system")
            .args(selector)
            .args(["config", "gateway-dns-plan"])
            .output()
            .unwrap();
        let error = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(3), "{error}");
        assert!(error.starts_with("CONFIG_INVALID:"), "{error}");
        assert!(error.contains(diagnostic), "{error}");
        assert!(output.stdout.is_empty());
    }

    assert_eq!(registry.list_scope(scope).unwrap(), vec![record]);
    assert_eq!(fs::read_to_string(&config).unwrap(), body);
    assert_eq!(fs::read(&sentinel).unwrap(), b"instance data");
}

#[cfg(feature = "test-support")]
#[test]
fn offline_cli_dispatch_restore_requires_complete_backup() {
    let dir = TempDir::new().unwrap();
    let binary = dir.path().join("ocd");
    fs::copy(env!("CARGO_BIN_EXE_ocd"), &binary).unwrap();
    let output = offline_command(&dir, binary)
        .args(["--system", "upgrade", "--restore"])
        .output()
        .unwrap();
    let error = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(5), "{error}");
    assert!(error.starts_with("RELEASE_UNSUPPORTED:"), "{error}");
    assert!(
        error.contains("a complete upgrade backup is not available"),
        "{error}"
    );
    assert!(output.stdout.is_empty());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[cfg(feature = "test-support")]
#[test]
fn offline_cli_dispatch_cf_rejects_invalid_project_before_tool_lookup() {
    let dir = TempDir::new().unwrap();
    let package = dir.path().join("node_modules/cf");
    fs::create_dir_all(&package).unwrap();
    fs::write(dir.path().join("outside.js"), b"").unwrap();
    fs::write(
        dir.path().join("cloudflare.config.ts"),
        b"export default {};\n",
    )
    .unwrap();
    fs::write(
        package.join("package.json"),
        br#"{"name":"cf","bin":{"cf":"../../outside.js"}}"#,
    )
    .unwrap();

    for (project, diagnostic) in [
        ("missing", "Cf project directory could not be canonicalized"),
        ("outside.js", "Cf project path must be a directory"),
        (".", "project-local Cf entry escapes its package"),
    ] {
        let output = offline_command(&dir, env!("CARGO_BIN_EXE_ocd"))
            .args(["--system", "cf", "--project", project, "deploy"])
            .output()
            .unwrap();
        let error = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(3), "{project}: {error}");
        assert!(error.starts_with("CF_INVALID:"), "{error}");
        assert!(error.contains(diagnostic), "{error}");
        assert!(output.stdout.is_empty());
    }
    assert!(!dir.path().join("registry").exists());
}

#[cfg(feature = "test-support")]
#[test]
fn offline_target_list_and_show_do_not_require_token_access() {
    let dir = TempDir::new().unwrap();
    let cli = || offline_command(&dir, env!("CARGO_BIN_EXE_ocd"));
    let empty = cli().args(["target", "list"]).output().unwrap();
    assert!(empty.status.success());
    assert_eq!(empty.stdout, b"No registered targets.\n");

    let registry_root = dir.path().join("registry/user");
    fs::create_dir_all(&registry_root).unwrap();
    common::set_private_dir(&registry_root);
    let token = common::canonicalize_local(dir.path())
        .unwrap()
        .join("deployer.token");
    common::write_file_mode(&token, b"offline-fixture-token\n", 0o600);
    let id = "01890f3c8b407cc0a000000000000001";
    let origin = "https://example.invalid";
    let added = cli()
        .args([
            "target",
            "add",
            "fixture",
            "--api-base-url",
            "https://example.invalid/client/v4",
            "--instance-id",
            id,
            "--token-file",
        ])
        .arg(&token)
        .output()
        .unwrap();
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    fs::remove_file(&token).unwrap();

    for (args, expected) in [
        (vec!["target", "list"], "NAME  ORIGIN  INSTANCE  TOKEN_FILE"),
        (vec!["target", "show", "fixture"], "TARGET fixture"),
    ] {
        let output = cli().args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.starts_with(expected), "{text}");
        assert!(text.contains(origin), "{text}");
        assert!(text.contains(id), "{text}");
        assert!(text.contains(token.to_str().unwrap()), "{text}");
        assert!(!token.exists());
    }
}
