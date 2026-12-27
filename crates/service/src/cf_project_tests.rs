use super::*;
use std::fs;

fn args(values: &[&str]) -> Vec<OsString> {
    values.iter().map(OsString::from).collect()
}

#[test]
fn preflight_recognizes_only_project_operations_and_real_flags() {
    for command in [
        vec!["deploy"],
        vec!["--mode", "production", "deploy"],
        vec!["--prebuilt=false", "deploy"],
        vec!["--quiet", "false", "deploy"],
        vec!["--local", "true", "deploy"],
        vec!["deploy", "--help", "false"],
        vec!["dev"],
        vec!["build"],
        vec!["workers", "versions", "create"],
        vec!["workers", "triggers", "deploy"],
        vec!["workers", "check"],
        vec!["previews", "deploy"],
        vec!["deploy", "--message", "--prebuilt"],
        vec!["deploy", "--message", "--help"],
        vec!["deploy", "--", "--prebuilt"],
        vec!["deploy", "--prebuilt=false"],
        vec!["deploy", "--prebuilt", "false"],
        vec!["deploy", "--prebuilt", "--no-prebuilt"],
        vec!["deploy", "--help=false"],
        vec!["dev", "--prebuilt"],
        vec!["--durable-objects-code-update-mode", "immediate", "deploy"],
        vec!["--durable-objects-code-update-max-delay", "30", "deploy"],
    ] {
        assert!(requires_config(&args(&command)), "{command:?}");
    }
    for command in [
        vec!["deploy", "--prebuilt"],
        vec!["--prebuilt", "deploy"],
        vec![
            "--mode",
            "production",
            "workers",
            "versions",
            "create",
            "--prebuilt",
        ],
        vec!["deploy", "--version"],
        vec!["-v", "deploy"],
        vec!["deploy", "--prebuilt=true"],
        vec!["deploy", "--prebuilt", "true"],
        vec!["deploy", "--help"],
        vec!["deploy", "-h"],
        vec!["workers", "versions", "create", "--prebuilt"],
        vec!["d1", "list"],
        vec!["cli", "search", "deploy"],
        vec!["schema", "deploy"],
        vec!["--help"],
        vec!["unknown"],
        vec!["workers"],
    ] {
        assert!(!requires_config(&args(&command)), "{command:?}");
    }
}

#[test]
fn preflight_diagnoses_all_legacy_files_without_editing_or_searching_parents() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("worker");
    fs::create_dir(&project).unwrap();
    fs::write(temp.path().join("cloudflare.config.ts"), "parent").unwrap();
    assert_eq!(
        preflight(&project, &args(&["deploy"]), &mut Vec::new())
            .unwrap_err()
            .code(),
        ErrorCode::CfInvalid
    );
    for name in ["wrangler.json", "wrangler.jsonc", "wrangler.toml"] {
        let single = temp.path().join(format!("single-{name}"));
        fs::create_dir(&single).unwrap();
        fs::write(single.join(name), "unchanged").unwrap();
        let mut diagnostic = Vec::new();
        let error = preflight(&single, &args(&["deploy"]), &mut diagnostic).unwrap_err();
        let expected_cmd = format!("cf migrate --wrangler-config ./{name} --dry-run");
        assert_eq!(error.code(), ErrorCode::WranglerProjectUnsupported);
        let diagnostic = String::from_utf8(diagnostic).unwrap();
        assert!(diagnostic.contains(&expected_cmd), "{diagnostic}");
        assert!(!diagnostic.contains("--bundler vite"), "{diagnostic}");
        assert!(error.to_string().contains(&expected_cmd), "{error}");
        assert!(!error.to_string().contains("--bundler vite"), "{error}");
        assert_eq!(fs::read_to_string(single.join(name)).unwrap(), "unchanged");
        assert_eq!(fs::read_dir(&single).unwrap().count(), 1);
    }

    for name in ["wrangler.json", "wrangler.jsonc", "wrangler.toml"] {
        fs::write(project.join(name), "unchanged").unwrap();
    }
    let mut diagnostic = Vec::new();
    let error = preflight(&project, &args(&["deploy"]), &mut diagnostic).unwrap_err();
    assert_eq!(error.code(), ErrorCode::WranglerProjectUnsupported);
    let diagnostic = String::from_utf8(diagnostic).unwrap();
    for name in ["wrangler.json", "wrangler.jsonc", "wrangler.toml"] {
        let expected_cmd = format!("cf migrate --wrangler-config ./{name} --dry-run");
        assert!(diagnostic.contains(&expected_cmd), "{diagnostic}");
        assert_eq!(fs::read_to_string(project.join(name)).unwrap(), "unchanged");
    }
    assert!(
        error
            .to_string()
            .contains("cf migrate --wrangler-config <exact-file> --dry-run"),
        "{error}"
    );
    assert_eq!(fs::read_dir(&project).unwrap().count(), 3);

    assert!(preflight(&project, &args(&["deploy", "--prebuilt"]), &mut Vec::new()).is_ok());
    assert!(preflight(&project, &args(&["d1", "list"]), &mut Vec::new()).is_ok());
    fs::write(
        project.join("cloudflare.config.ts"),
        "throw new Error('migration TODO')",
    )
    .unwrap();
    assert!(preflight(&project, &args(&["deploy"]), &mut Vec::new()).is_ok());
}

#[test]
fn preflight_detects_rust_and_python_manifests_lockfiles_and_missing_tool_hints() {
    let temp = tempfile::tempdir().unwrap();
    let rust_project = temp.path().join("rust-worker");
    fs::create_dir(&rust_project).unwrap();
    fs::write(
        rust_project.join("Cargo.toml"),
        "[package]\nname = \"rust-worker\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(rust_project.join("Cargo.lock"), "# lock\n").unwrap();

    let all_missing = |_: &Path, _: bool, _: bool| ToolStatus {
        wasm32_target: false,
        worker_build: false,
        uv: false,
        pywrangler: false,
    };
    let all_present = |_: &Path, _: bool, _: bool| ToolStatus {
        wasm32_target: true,
        worker_build: true,
        uv: true,
        pywrangler: true,
    };

    let mut diagnostic = Vec::new();
    let err = preflight_with_probe(
        &rust_project,
        &args(&["deploy"]),
        &mut diagnostic,
        all_missing,
    )
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::CfInvalid);
    assert!(err.to_string().contains("Cargo.toml"), "{err}");
    let diag = String::from_utf8(diagnostic).unwrap();
    assert!(
        diag.contains("CF_PROJECT language=rust manifest=Cargo.toml lockfile=Cargo.lock"),
        "{diag}"
    );
    assert!(
        diag.contains("tool=wasm32-unknown-unknown")
            && diag.contains("rustup target add wasm32-unknown-unknown"),
        "{diag}"
    );
    assert!(
        diag.contains("tool=worker-build") && diag.contains("cargo install worker-build"),
        "{diag}"
    );
    assert_eq!(fs::read_dir(&rust_project).unwrap().count(), 2);

    fs::write(
        rust_project.join("cloudflare.config.ts"),
        "export default {};\n",
    )
    .unwrap();
    let mut present_diag = Vec::new();
    assert!(
        preflight_with_probe(
            &rust_project,
            &args(&["build"]),
            &mut present_diag,
            all_present,
        )
        .is_ok()
    );
    let present_diag = String::from_utf8(present_diag).unwrap();
    assert!(
        present_diag.contains("CF_PROJECT language=rust"),
        "{present_diag}"
    );
    assert!(!present_diag.contains("CF_TOOL_HINT"), "{present_diag}");

    let python_project = temp.path().join("python-worker");
    fs::create_dir(&python_project).unwrap();
    fs::write(
        python_project.join("pyproject.toml"),
        "[project]\nname = \"py-worker\"\n",
    )
    .unwrap();
    fs::write(python_project.join("uv.lock"), "version = 1\n").unwrap();

    let mut py_diag = Vec::new();
    let err = preflight_with_probe(
        &python_project,
        &args(&["deploy"]),
        &mut py_diag,
        all_missing,
    )
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::CfInvalid);
    assert!(err.to_string().contains("pyproject.toml"), "{err}");
    let py_diag = String::from_utf8(py_diag).unwrap();
    assert!(
        py_diag.contains("CF_PROJECT language=python manifest=pyproject.toml lockfile=uv.lock"),
        "{py_diag}"
    );
    assert!(py_diag.contains("tool=uv"), "{py_diag}");
    assert!(
        py_diag.contains("tool=pywrangler") && py_diag.contains("uv tool install workers-py"),
        "{py_diag}"
    );
    assert!(
        preflight_with_probe(
            &python_project,
            &args(&["deploy", "--prebuilt"]),
            &mut Vec::new(),
            all_missing,
        )
        .is_ok()
    );
}

#[test]
fn preflight_requires_explicit_selection_for_multi_entrypoint_workspaces() {
    let temp = tempfile::tempdir().unwrap();
    let all_present = |_: &Path, _: bool, _: bool| ToolStatus {
        wasm32_target: true,
        worker_build: true,
        uv: true,
        pywrangler: true,
    };

    // Case 1: Cargo workspace with multiple members and no root package or cloudflare.config.ts.
    let cargo_ws = temp.path().join("cargo-ws");
    fs::create_dir(&cargo_ws).unwrap();
    fs::write(
        cargo_ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"workers/api\", \"workers/cron\"]\n",
    )
    .unwrap();
    let mut diag = Vec::new();
    let err =
        preflight_with_probe(&cargo_ws, &args(&["deploy"]), &mut diag, all_present).unwrap_err();
    assert_eq!(err.code(), ErrorCode::CfInvalid);
    assert!(err.to_string().contains("--project"), "{err}");
    let diag = String::from_utf8(diag).unwrap();
    assert!(
        diag.contains("CF_WORKSPACE_ENTRYPOINT path=./workers/api"),
        "{diag}"
    );
    assert!(
        diag.contains("CF_WORKSPACE_ENTRYPOINT path=./workers/cron"),
        "{diag}"
    );

    // Case 2: Both Cargo.toml and pyproject.toml in one directory without cloudflare.config.ts.
    let dual = temp.path().join("dual-lang");
    fs::create_dir(&dual).unwrap();
    fs::write(dual.join("Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();
    fs::write(dual.join("pyproject.toml"), "[project]\nname = \"b\"\n").unwrap();
    let mut diag = Vec::new();
    let err = preflight_with_probe(&dual, &args(&["deploy"]), &mut diag, all_present).unwrap_err();
    assert_eq!(err.code(), ErrorCode::CfInvalid);
    assert!(
        err.to_string()
            .contains("multiple Worker language entrypoints"),
        "{err}"
    );
    let diag = String::from_utf8(diag).unwrap();
    assert!(
        diag.contains("CF_WORKSPACE_ENTRYPOINT path=./Cargo.toml"),
        "{diag}"
    );
    assert!(
        diag.contains("CF_WORKSPACE_ENTRYPOINT path=./pyproject.toml"),
        "{diag}"
    );

    // Case 3: Multi-worker monorepo root with child directories.
    let mono = temp.path().join("monorepo");
    fs::create_dir_all(mono.join("api")).unwrap();
    fs::create_dir_all(mono.join("worker-py")).unwrap();
    fs::write(
        mono.join("api/cloudflare.config.ts"),
        "export default {};\n",
    )
    .unwrap();
    fs::write(
        mono.join("worker-py/pyproject.toml"),
        "[project]\nname = \"w\"\n",
    )
    .unwrap();
    let mut diag = Vec::new();
    let err = preflight_with_probe(&mono, &args(&["deploy"]), &mut diag, all_present).unwrap_err();
    assert_eq!(err.code(), ErrorCode::CfInvalid);
    assert!(err.to_string().contains("--project"), "{err}");
    let diag = String::from_utf8(diag).unwrap();
    assert!(
        diag.contains("CF_WORKSPACE_ENTRYPOINT path=./api"),
        "{diag}"
    );
    assert!(
        diag.contains("CF_WORKSPACE_ENTRYPOINT path=./worker-py"),
        "{diag}"
    );
}
