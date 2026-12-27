//! File-only project preflight before credentials or upstream autoconfiguration.

use open_compute_core::{ErrorCode, PlatformError};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const MAX_WORKSPACE_SCAN_ENTRIES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ToolStatus {
    wasm32_target: bool,
    worker_build: bool,
    uv: bool,
    pywrangler: bool,
}

#[derive(Debug, Default)]
struct ProjectManifests {
    has_cloudflare_config: bool,
    has_cargo_toml: bool,
    has_cargo_lock: bool,
    has_pyproject_toml: bool,
    has_uv_lock: bool,
    cargo_workspace_members: Vec<String>,
    cargo_has_package: bool,
    child_entrypoints: Vec<String>,
}

pub(super) fn preflight(
    project: &Path,
    arguments: &[OsString],
    diagnostic: &mut impl Write,
) -> Result<(), PlatformError> {
    preflight_with_probe(project, arguments, diagnostic, probe_local_tools)
}

fn preflight_with_probe(
    project: &Path,
    arguments: &[OsString],
    diagnostic: &mut impl Write,
    probe: impl FnOnce(&Path, bool, bool) -> ToolStatus,
) -> Result<(), PlatformError> {
    if !requires_config(arguments) {
        return Ok(());
    }
    let manifests = inspect_manifests(project);
    let tools = if manifests.has_cargo_toml || manifests.has_pyproject_toml {
        Some(probe(
            project,
            manifests.has_cargo_toml,
            manifests.has_pyproject_toml,
        ))
    } else {
        None
    };
    if let Some(tools) = tools {
        emit_language_diagnostics(&manifests, tools, diagnostic)?;
    }
    if manifests.has_cloudflare_config {
        return Ok(());
    }
    let legacy = ["wrangler.json", "wrangler.jsonc", "wrangler.toml"]
        .into_iter()
        .filter(|name| project.join(name).is_file())
        .collect::<Vec<_>>();
    if !legacy.is_empty() {
        return legacy_wrangler_error(&legacy, diagnostic);
    }
    if manifests.has_cargo_toml
        && !manifests.cargo_has_package
        && !manifests.cargo_workspace_members.is_empty()
    {
        for member in &manifests.cargo_workspace_members {
            writeln!(
                diagnostic,
                "CF_WORKSPACE_ENTRYPOINT path=./{member} language=rust"
            )
            .map_err(diag_error)?;
        }
        return Err(PlatformError::new(
            ErrorCode::CfInvalid,
            "multiple or workspace Cargo entrypoints detected without cloudflare.config.ts; select one explicitly with --project <member-dir>. No files were changed by ocd.",
        ));
    }
    if manifests.has_cargo_toml && manifests.has_pyproject_toml {
        writeln!(
            diagnostic,
            "CF_WORKSPACE_ENTRYPOINT path=./Cargo.toml language=rust"
        )
        .map_err(diag_error)?;
        writeln!(
            diagnostic,
            "CF_WORKSPACE_ENTRYPOINT path=./pyproject.toml language=python"
        )
        .map_err(diag_error)?;
        return Err(PlatformError::new(
            ErrorCode::CfInvalid,
            "multiple Worker language entrypoints detected (Cargo.toml and pyproject.toml); select one explicitly in cloudflare.config.ts or pass --project <dir>. No files were changed by ocd.",
        ));
    }
    if manifests.has_cargo_toml {
        return Err(PlatformError::new(
            ErrorCode::CfInvalid,
            "cloudflare.config.ts is missing for Rust Worker project (Cargo.toml); configure cloudflare.config.ts or build with worker-build and deploy with --prebuilt. No files were changed by ocd.",
        ));
    }
    if manifests.has_pyproject_toml {
        return Err(PlatformError::new(
            ErrorCode::CfInvalid,
            "cloudflare.config.ts is missing for Python Worker project (pyproject.toml); configure cloudflare.config.ts or build with pywrangler and deploy with --prebuilt. No files were changed by ocd.",
        ));
    }
    if manifests.child_entrypoints.len() > 1 {
        for entry in &manifests.child_entrypoints {
            writeln!(diagnostic, "CF_WORKSPACE_ENTRYPOINT path=./{entry}").map_err(diag_error)?;
        }
        return Err(PlatformError::new(
            ErrorCode::CfInvalid,
            "multiple Worker project entrypoints found in subdirectories; select one explicitly with --project <dir>. No files were changed by ocd.",
        ));
    }
    Err(PlatformError::new(
        ErrorCode::CfInvalid,
        "cloudflare.config.ts is missing; run cf init or configure the official builder explicitly. No files were changed by ocd.",
    ))
}

fn legacy_wrangler_error(
    legacy: &[&str],
    diagnostic: &mut impl Write,
) -> Result<(), PlatformError> {
    for file in legacy {
        writeln!(
            diagnostic,
            "Found ./{file}; migrate explicitly with cf migrate --wrangler-config ./{file} --dry-run"
        )
        .map_err(diag_error)?;
    }
    let message = match legacy {
        ["wrangler.json"] => {
            "cloudflare.config.ts is missing; run cf migrate --wrangler-config ./wrangler.json --dry-run. Complete the required follow-up steps, then retry. No files were changed by ocd."
        }
        ["wrangler.jsonc"] => {
            "cloudflare.config.ts is missing; run cf migrate --wrangler-config ./wrangler.jsonc --dry-run. Complete the required follow-up steps, then retry. No files were changed by ocd."
        }
        ["wrangler.toml"] => {
            "cloudflare.config.ts is missing; run cf migrate --wrangler-config ./wrangler.toml --dry-run. Complete the required follow-up steps, then retry. No files were changed by ocd."
        }
        _ => {
            "cloudflare.config.ts is missing; select an exact Wrangler file and run cf migrate --wrangler-config <exact-file> --dry-run. Complete the required follow-up steps, then retry. No files were changed by ocd."
        }
    };
    Err(PlatformError::new(
        ErrorCode::WranglerProjectUnsupported,
        message,
    ))
}

fn emit_language_diagnostics(
    manifests: &ProjectManifests,
    tools: ToolStatus,
    diagnostic: &mut impl Write,
) -> Result<(), PlatformError> {
    if manifests.has_cargo_toml {
        let lockfile = if manifests.has_cargo_lock {
            "Cargo.lock"
        } else {
            "none"
        };
        writeln!(
            diagnostic,
            "CF_PROJECT language=rust manifest=Cargo.toml lockfile={lockfile}"
        )
        .map_err(diag_error)?;
        if !tools.wasm32_target {
            writeln!(
                diagnostic,
                "CF_TOOL_HINT language=rust tool=wasm32-unknown-unknown install=\"rustup target add wasm32-unknown-unknown\""
            )
            .map_err(diag_error)?;
        }
        if !tools.worker_build {
            writeln!(
                diagnostic,
                "CF_TOOL_HINT language=rust tool=worker-build install=\"cargo install worker-build\""
            )
            .map_err(diag_error)?;
        }
    }
    if manifests.has_pyproject_toml {
        let lockfile = if manifests.has_uv_lock {
            "uv.lock"
        } else {
            "none"
        };
        writeln!(
            diagnostic,
            "CF_PROJECT language=python manifest=pyproject.toml lockfile={lockfile}"
        )
        .map_err(diag_error)?;
        if !tools.uv {
            writeln!(
                diagnostic,
                "CF_TOOL_HINT language=python tool=uv install=\"https://docs.astral.sh/uv/getting-started/installation/\""
            )
            .map_err(diag_error)?;
        }
        if !tools.pywrangler {
            writeln!(
                diagnostic,
                "CF_TOOL_HINT language=python tool=pywrangler install=\"uv tool install workers-py\""
            )
            .map_err(diag_error)?;
        }
    }
    Ok(())
}

fn inspect_manifests(project: &Path) -> ProjectManifests {
    let mut manifests = ProjectManifests {
        has_cloudflare_config: project.join("cloudflare.config.ts").is_file(),
        has_cargo_toml: project.join("Cargo.toml").is_file(),
        has_cargo_lock: project.join("Cargo.lock").is_file(),
        has_pyproject_toml: project.join("pyproject.toml").is_file(),
        has_uv_lock: project.join("uv.lock").is_file(),
        ..ProjectManifests::default()
    };
    if manifests.has_cargo_toml {
        let (has_package, members) = inspect_cargo_toml(&project.join("Cargo.toml"));
        manifests.cargo_has_package = has_package;
        manifests.cargo_workspace_members = members;
    }
    if !manifests.has_cloudflare_config
        && !manifests.has_cargo_toml
        && !manifests.has_pyproject_toml
    {
        manifests.child_entrypoints = scan_child_entrypoints(project);
    }
    manifests
}

fn inspect_cargo_toml(path: &Path) -> (bool, Vec<String>) {
    let Ok(meta) = fs::metadata(path) else {
        return (false, Vec::new());
    };
    if !meta.is_file() || meta.len() > MAX_MANIFEST_BYTES {
        return (false, Vec::new());
    }
    let Ok(text) = fs::read_to_string(path) else {
        return (false, Vec::new());
    };
    let Ok(parsed) = toml::from_str::<toml::Value>(&text) else {
        return (false, Vec::new());
    };
    let has_package = parsed.get("package").is_some_and(toml::Value::is_table);
    let mut members = parsed
        .get("workspace")
        .and_then(|workspace| workspace.get("members"))
        .and_then(toml::Value::as_array)
        .map_or_else(Vec::new, |items| {
            items
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        });
    members.sort();
    members.dedup();
    (has_package, members)
}

fn scan_child_entrypoints(project: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(project) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten().take(MAX_WORKSPACE_SCAN_ENTRIES) {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with('.') || matches!(name, "node_modules" | "target") {
            continue;
        }
        let child = entry.path();
        if child.join("cloudflare.config.ts").is_file()
            || child.join("Cargo.toml").is_file()
            || child.join("pyproject.toml").is_file()
        {
            found.push(name.to_owned());
        }
    }
    found.sort();
    found
}

fn probe_local_tools(project: &Path, check_rust: bool, check_python: bool) -> ToolStatus {
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let wasm32_target = check_rust && has_wasm32_target(project);
    let worker_build = check_rust && has_worker_build(&path_var);
    let uv = check_python && has_project_or_path_tool(project, &path_var, "uv");
    let pywrangler = check_python && has_project_or_path_tool(project, &path_var, "pywrangler");
    ToolStatus {
        wasm32_target,
        worker_build,
        uv,
        pywrangler,
    }
}

fn has_wasm32_target(project: &Path) -> bool {
    const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
    let Ok(mut child) = Command::new("rustc")
        .args(["--print", "sysroot"])
        .current_dir(project)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        use std::io::Read as _;
        let mut buf = Vec::with_capacity(256);
        if let Some(out) = stdout {
            let _ = out.take(16 * 1024).read_to_end(&mut buf);
        }
        buf
    });
    let deadline = std::time::Instant::now() + PROBE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let raw = reader.join().unwrap_or_default();
    let Some(status) = status else {
        return false;
    };
    if !status.success() {
        return false;
    }
    let Ok(sysroot) = std::str::from_utf8(&raw) else {
        return false;
    };
    let sysroot = sysroot.trim();
    !sysroot.is_empty()
        && Path::new(sysroot)
            .join("lib/rustlib/wasm32-unknown-unknown")
            .is_dir()
}

fn has_worker_build(path_var: &OsStr) -> bool {
    if find_in_path(path_var, "worker-build") {
        return true;
    }
    let cargo_bins = [
        std::env::var_os("CARGO_HOME").map(|root| PathBuf::from(root).join("bin")),
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo/bin")),
    ];
    cargo_bins
        .into_iter()
        .flatten()
        .any(|bin| has_executable(&bin, "worker-build"))
}

fn has_project_or_path_tool(project: &Path, path_var: &OsStr, tool: &str) -> bool {
    let venv_dirs = [project.join(".venv/bin"), project.join(".venv/Scripts")];
    if venv_dirs.iter().any(|dir| has_executable(dir, tool)) {
        return true;
    }
    find_in_path(path_var, tool)
}

fn find_in_path(path_var: &OsStr, tool: &str) -> bool {
    std::env::split_paths(path_var).any(|dir| has_executable(&dir, tool))
}

fn has_executable(dir: &Path, tool: &str) -> bool {
    let candidates: &[String] = if cfg!(windows) {
        &[format!("{tool}.exe"), tool.to_owned()]
    } else {
        &[tool.to_owned()]
    };
    candidates.iter().any(|name| {
        let full = dir.join(name);
        let Ok(meta) = fs::metadata(&full) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            true
        }
    })
}

fn diag_error(_: std::io::Error) -> PlatformError {
    PlatformError::new(ErrorCode::CfInvalid, "failed to write project diagnostics")
}

fn requires_config(arguments: &[OsString]) -> bool {
    let prefixes: &[&[&str]] = &[
        &["deploy"],
        &["dev"],
        &["build"],
        &["workers", "versions", "create"],
        &["workers", "triggers", "deploy"],
        &["workers", "check"],
        &["previews", "deploy"],
    ];
    let mut words = Vec::new();
    let mut prebuilt = false;
    let mut args = arguments.iter();
    while let Some(argument) = args.next() {
        let Some(argument) = argument.to_str() else {
            continue;
        };
        if argument == "--" {
            break;
        }
        let (flag, value) = argument
            .split_once('=')
            .map_or((argument, None), |(k, v)| (k, Some(v)));
        match flag {
            "--mode"
            | "-m"
            | "--profile"
            | "--zone"
            | "-z"
            | "--persist-to"
            | "--tag"
            | "--message"
            | "--secrets-file"
            | "--worker"
            | "--dispatch-namespace"
            | "--containers-rollout"
            | "--durable-objects-code-update-mode"
            | "--durable-objects-code-update-max-delay" => {
                if value.is_none() {
                    args.next();
                }
            }
            "--help" | "-h" | "--version" | "-v" | "--quiet" | "-q" | "--local" => {
                let mut enabled = value != Some("false");
                if value.is_none()
                    && args
                        .clone()
                        .next()
                        .is_some_and(|s| s == "false" || s == "true")
                {
                    enabled = args.next().is_some_and(|s| s == "true");
                }
                if enabled && matches!(flag, "--help" | "-h" | "--version" | "-v") {
                    return false;
                }
            }
            "--prebuilt" => {
                prebuilt = value != Some("false");
                if value.is_none()
                    && args
                        .clone()
                        .next()
                        .is_some_and(|s| s == "false" || s == "true")
                {
                    prebuilt = args.next().is_some_and(|s| s == "true");
                }
            }
            "--no-prebuilt" => prebuilt = false,
            _ if !argument.starts_with('-') && words.len() < 3 => words.push(argument),
            _ => {}
        }
    }
    let Some(prefix) = prefixes.iter().find(|prefix| words.starts_with(prefix)) else {
        return false;
    };
    let accepts_prebuilt = !matches!(prefix[0], "dev" | "build") && *prefix != ["workers", "check"];
    !(accepts_prebuilt && prebuilt)
}

#[cfg(test)]
#[path = "cf_project_tests.rs"]
mod tests;
