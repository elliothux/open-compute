//! Isolated build execution for `direct_upload`, opt-in CLI `local_build`, and P29.3 `broker_build`.
//!
//! Invariant #1: Deploy credentials / Bearer tokens / Worker secrets are NEVER passed into
//! local or Container Broker build environments. Build output is scrubbed across chunks by
//! [`ChunkedRedactor`].

use super::inspect::{StaticProjectInspection, is_direct_upload_eligible};
use super::{DeployBuildMode, DeployExecuteRequest, DeployPlan};
use crate::builds::logs::{BuildLogBuffer, ChunkedRedactor};
use crate::http::HttpState;
use base64::Engine as _;
use open_compute_core::{ErrorCode, PlatformError, Redactor};
use open_compute_workers::{BundleLimits, ModuleInput, ModuleType, validate_asset_path};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

const LOCAL_BUILD_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_SOURCE_MODULES: usize = 256;
const MAX_D1_MIGRATION_BYTES: u64 = 1024 * 1024;
const MAX_ASSET_FILES: usize = 4_096;
const MAX_ASSET_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_ASSET_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

/// One validated static asset collected from `assets.directory`.
#[derive(Clone, Debug)]
pub struct CollectedAsset {
    pub path: String,
    pub bytes: Vec<u8>,
    pub sha256: [u8; 32],
    pub wrangler_hash: String,
    pub size: u64,
    pub content_type: String,
}

/// Validated static assets manifest and routing config carried through `BuildArtifact`.
#[derive(Clone, Debug)]
pub struct AssetBundle {
    pub binding: Option<String>,
    pub html_handling: Option<String>,
    pub not_found_handling: Option<String>,
    pub run_worker_first: Option<serde_json::Value>,
    pub entries: Vec<CollectedAsset>,
}

/// Verified artifact output produced by the executor and consumed by `deploy::publish`.
#[derive(Clone, Debug)]
pub struct BuildArtifact {
    pub main_module: Option<String>,
    pub modules: Vec<ModuleInput>,
    pub assets: Option<AssetBundle>,
    pub compatibility_date: String,
    pub compatibility_flags: Vec<String>,
    pub plain_vars: BTreeMap<String, String>,
    pub d1_migration_sqls: Vec<DatabaseMigrationBundle>,
    pub scrubbed_logs: Vec<u8>,
    pub logs_truncated: bool,
}

/// SQL migration statements loaded from disk for one D1 database.
#[derive(Clone, Debug)]
pub struct DatabaseMigrationBundle {
    pub database_name: String,
    pub binding_name: String,
    pub files: Vec<(String, String)>,
}

/// Produce a [`BuildArtifact`] according to `plan.build_mode`.
pub async fn build_artifact(
    state: &HttpState,
    plan: &DeployPlan,
    inspection: &StaticProjectInspection,
    project_dir: &Path,
    request: &DeployExecuteRequest,
) -> Result<BuildArtifact, PlatformError> {
    let mut redactor = ChunkedRedactor::new(Redactor::new(), 0);
    for secret in request.secrets.values() {
        redactor.register_str(secret.expose());
    }
    let mut logs = BuildLogBuffer::new(redactor);
    logs.push_line(&format!(
        "[deploy] mode={} script={} commit={} subdir={}",
        plan.build_mode.as_str(),
        plan.script_name,
        plan.commit_oid,
        plan.subdir
    ));

    match plan.build_mode {
        DeployBuildMode::DirectUpload => {
            logs.push_line("[deploy] direct_upload: skipping external build tools");
            collect_direct_artifact(project_dir, inspection, logs)
        }
        DeployBuildMode::LocalBuild => {
            if !request.allow_local_build {
                return Err(PlatformError::new(
                    ErrorCode::ConfigInvalid,
                    "local_build is only permitted from explicit CLI opt-in",
                ));
            }
            execute_local_build(state, project_dir, inspection, request, logs).await
        }
        DeployBuildMode::BrokerBuild => {
            execute_broker_build(state, project_dir, inspection, request, logs).await
        }
    }
}

pub(crate) fn collect_direct_artifact(
    project_dir: &Path,
    inspection: &StaticProjectInspection,
    mut logs: BuildLogBuffer,
) -> Result<BuildArtifact, PlatformError> {
    if inspection.assets_has_unsupported_config {
        return Err(PlatformError::new(
            ErrorCode::AssetConfigUnsupported,
            "Static Assets _headers and _redirects are not supported by this release",
        ));
    }

    let (main_module, modules) = if let Some(main_entry) = inspection.main_entry.as_deref() {
        let main_rel = normalize_module_rel(main_entry)?;
        let main_path = project_dir.join(&main_rel);
        let main_meta = fs::symlink_metadata(&main_path).map_err(|_| {
            PlatformError::new(
                ErrorCode::ResourceNotFound,
                "declared main module does not exist in repository",
            )
        })?;
        if !main_meta.is_file() || open_compute_host::is_reparse_point(&main_meta) {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "declared main module must be a regular file",
            ));
        }

        let mut modules = Vec::new();
        let mut total_bytes = 0_usize;
        let source_dir = main_path.parent().unwrap_or(project_dir);
        collect_js_modules(
            project_dir,
            source_dir,
            &mut modules,
            &mut total_bytes,
            BundleLimits::DEFAULT.max_total_module_bytes,
        )?;

        // Ensure the main module is always present even if it lives outside the sibling scan.
        if !modules.iter().any(|m| m.name == main_rel) {
            let bytes = fs::read(&main_path).map_err(|_| {
                PlatformError::new(ErrorCode::ResourceUnavailable, "failed to read main module")
            })?;
            modules.push(ModuleInput {
                name: main_rel.clone(),
                module_type: module_type_for_path(&main_rel),
                bytes,
            });
        }
        (Some(main_rel), modules)
    } else if inspection.assets_directory.is_some() {
        (None, Vec::new())
    } else {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "cloudflare.config.ts must specify a static `main` module or `assets.directory` for direct_upload",
        ));
    };

    let assets = if let Some(assets_dir) = inspection.assets_directory.as_deref() {
        Some(collect_asset_bundle(project_dir, assets_dir, inspection)?)
    } else {
        None
    };

    let d1_migration_sqls = load_d1_migrations(project_dir, inspection)?;
    logs.push_line(&format!(
        "[deploy] collected {} module(s), {} asset(s), {} D1 migration set(s)",
        modules.len(),
        assets.as_ref().map_or(0, |a| a.entries.len()),
        d1_migration_sqls.len()
    ));
    let (scrubbed_logs, logs_truncated) = logs.finish();

    Ok(BuildArtifact {
        main_module,
        modules,
        assets,
        compatibility_date: inspection
            .compatibility_date
            .clone()
            .unwrap_or_else(|| "2026-01-01".to_owned()),
        compatibility_flags: inspection.compatibility_flags.clone(),
        plain_vars: inspection.plain_vars.clone(),
        d1_migration_sqls,
        scrubbed_logs,
        logs_truncated,
    })
}

async fn execute_local_build(
    state: &HttpState,
    project_dir: &Path,
    inspection: &StaticProjectInspection,
    request: &DeployExecuteRequest,
    mut logs: BuildLogBuffer,
) -> Result<BuildArtifact, PlatformError> {
    let tmp_root = state.platform_storage().data_dir().root().join("tmp");
    open_compute_storage::fs::ensure_dir_secure(&tmp_root)?;
    let workspace = crate::task_workspace::create(&tmp_root, "p29-local-build-")?;
    let work_dir = workspace.path().join("src");
    copy_dir_regular_only(project_dir, &work_dir)?;

    let effective_cmd = request
        .build_command_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            inspection
                .build_command
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            inspection
                .has_package_build_script
                .then_some("npm run build")
        });

    if let Some(build_cmd) = effective_cmd {
        logs.push_line("[local_build] running isolated build command in sanitized environment");
        run_sanitized_build_command(
            build_cmd,
            &work_dir,
            workspace.path(),
            LOCAL_BUILD_TIMEOUT,
            &mut logs,
        )
        .await?;
    }

    let _ = crate::task_workspace::mark_completed(workspace.path());
    collect_direct_artifact(&work_dir, inspection, logs)
}

/// Run a shell build command in a cleared environment with bounded streaming log capture
/// (`BuildLogBuffer` enforces `MAX_BUILD_LOG_BYTES`) and explicit kill + reap on timeout.
pub(crate) async fn run_sanitized_build_command(
    build_cmd: &str,
    work_dir: &Path,
    tmp_home: &Path,
    timeout: Duration,
    logs: &mut BuildLogBuffer,
) -> Result<(), PlatformError> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt as _;

    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(build_cmd)
        .current_dir(work_dir)
        // Invariant #1: strip ALL parent environment variables so deploy credentials never leak into builds!
        .env_clear()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Ok(path) = std::env::var("PATH") {
        cmd.env("PATH", path);
    }
    cmd.env("HOME", tmp_home);
    cmd.env("TMPDIR", tmp_home);
    cmd.env("NO_COLOR", "1");

    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd.spawn().map_err(|_| {
        PlatformError::new(
            ErrorCode::ResourceUnavailable,
            "failed to spawn local build command",
        )
    })?;
    // Declared after `child` so drop order terminates the process group before `child` is dropped.
    #[cfg(unix)]
    let mut pgid_guard = ProcessGroupGuard::from_child_id(child.id());
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(32);
    let stdout_task = child.stdout.take().map(|mut pipe| {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut buf = [0_u8; 8192];
            while let Ok(read) = pipe.read(&mut buf).await {
                if read == 0 || tx.send(buf[..read].to_vec()).await.is_err() {
                    break;
                }
            }
        })
    });
    let stderr_task = child.stderr.take().map(|mut pipe| {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut buf = [0_u8; 8192];
            while let Ok(read) = pipe.read(&mut buf).await {
                if read == 0 || tx.send(buf[..read].to_vec()).await.is_err() {
                    break;
                }
            }
        })
    });
    drop(tx);

    let overall_deadline = tokio::time::Instant::now() + timeout;
    let mut exit_status = None;
    let mut drain_deadline = overall_deadline;
    let mut open_senders = true;
    while exit_status.is_none() || open_senders {
        let active_deadline = if exit_status.is_some() {
            drain_deadline
        } else {
            overall_deadline
        };
        tokio::select! {
            chunk = rx.recv(), if open_senders => {
                match chunk {
                    Some(bytes) => logs.push_bytes(&bytes),
                    None => open_senders = false,
                }
            }
            wait_res = child.wait(), if exit_status.is_none() => {
                #[cfg(unix)]
                pgid_guard.disarm();
                let status = wait_res.map_err(|_| {
                    PlatformError::new(
                        ErrorCode::ResourceUnavailable,
                        "failed while waiting for local build command",
                    )
                })?;
                exit_status = Some(status);
                drain_deadline = overall_deadline.min(tokio::time::Instant::now() + Duration::from_secs(2));
            }
            () = tokio::time::sleep_until(active_deadline) => {
                if exit_status.is_none() {
                    #[cfg(unix)]
                    pgid_guard.kill_now();
                    #[cfg(not(unix))]
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    if let Some(task) = stdout_task {
                        task.abort();
                    }
                    if let Some(task) = stderr_task {
                        task.abort();
                    }
                    logs.push_bytes(
                        format!(
                            "\nlocal build command timed out after {}s\n",
                            timeout.as_secs()
                        )
                        .as_bytes(),
                    );
                    return Err(PlatformError::new(
                        ErrorCode::ResourceUnavailable,
                        "local build command timed out",
                    ));
                }
                if let Some(task) = stdout_task {
                    task.abort();
                }
                if let Some(task) = stderr_task {
                    task.abort();
                }
                break;
            }
        }
    }

    if !exit_status.is_some_and(|status| status.success()) {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "local build command exited with a non-zero status",
        ));
    }
    Ok(())
}

#[cfg(unix)]
struct ProcessGroupGuard(Option<rustix::process::Pid>);

#[cfg(unix)]
impl ProcessGroupGuard {
    fn from_child_id(child_id: Option<u32>) -> Self {
        let pgid = child_id
            .and_then(|pid| i32::try_from(pid).ok())
            .and_then(rustix::process::Pid::from_raw);
        Self(pgid)
    }

    fn disarm(&mut self) {
        self.0 = None;
    }

    fn kill_now(&mut self) {
        if let Some(pgid) = self.0.take() {
            match rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL) {
                Ok(()) | Err(rustix::io::Errno::SRCH) => {}
                Err(err) => {
                    tracing::debug!(errno = %err, "failed to kill local build process group");
                }
            }
        }
    }
}

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_now();
    }
}

async fn execute_broker_build(
    state: &HttpState,
    project_dir: &Path,
    inspection: &StaticProjectInspection,
    request: &DeployExecuteRequest,
    mut logs: BuildLogBuffer,
) -> Result<BuildArtifact, PlatformError> {
    let Some(containers) = state.container_service() else {
        return Err(PlatformError::new(
            ErrorCode::RuntimeUnavailable,
            "BROKER_UNAVAILABLE: Container Broker is absent or unqualified; server-side build scripts are refused",
        ));
    };
    containers.ensure_active().await.map_err(|_| {
        PlatformError::new(
            ErrorCode::RuntimeUnavailable,
            "BROKER_UNAVAILABLE: Container Broker qualification check failed",
        )
    })?;

    // Never silently skip a declared build command or non-JS compilation to publish a stale .js file!
    let has_override_cmd = request
        .build_command_override
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    if has_override_cmd || !is_direct_upload_eligible(inspection) {
        return Err(PlatformError::new(
            ErrorCode::RuntimeUnavailable,
            "BROKER_BUILD_IMAGE_REQUIRED: declared build command or non-JS compilation requires an isolated OCI build image; configure one or run `ocd deploy` locally",
        ));
    }

    logs.push_line(
        "[broker_build] verified qualified Container Broker for prebuilt direct-eligible artifact",
    );
    collect_direct_artifact(project_dir, inspection, logs)
}

fn load_d1_migrations(
    project_dir: &Path,
    inspection: &StaticProjectInspection,
) -> Result<Vec<DatabaseMigrationBundle>, PlatformError> {
    let mut bundles = Vec::new();
    for decl in &inspection.d1_migrations {
        let mut files = Vec::new();
        for file_name in &decl.migration_files {
            let path = project_dir.join(&decl.migrations_dir).join(file_name);
            let meta = fs::symlink_metadata(&path).map_err(|_| {
                PlatformError::new(
                    ErrorCode::ResourceNotFound,
                    "D1 migration file is unavailable",
                )
            })?;
            if !meta.is_file() || meta.len() > MAX_D1_MIGRATION_BYTES {
                return Err(PlatformError::new(
                    ErrorCode::BundleTooLarge,
                    "D1 migration file exceeds size bound",
                ));
            }
            let sql = fs::read_to_string(&path).map_err(|_| {
                PlatformError::new(ErrorCode::ConfigInvalid, "D1 migration is not valid UTF-8")
            })?;
            files.push((file_name.clone(), sql));
        }
        bundles.push(DatabaseMigrationBundle {
            database_name: decl.database_name.clone(),
            binding_name: decl.binding_name.clone(),
            files,
        });
    }
    Ok(bundles)
}

fn collect_js_modules(
    project_root: &Path,
    dir: &Path,
    modules: &mut Vec<ModuleInput>,
    total_bytes: &mut usize,
    max_total: usize,
) -> Result<(), PlatformError> {
    if !dir.is_dir() {
        return Ok(());
    }
    let mut entries = fs::read_dir(dir)
        .map_err(|_| PlatformError::new(ErrorCode::ResourceUnavailable, "cannot read source dir"))?
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let file_type = entry.file_type().map_err(|_| {
            PlatformError::new(ErrorCode::ResourceUnavailable, "cannot stat source entry")
        })?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') || matches!(name_str, "node_modules" | "target" | "migrations")
        {
            continue;
        }
        if file_type.is_symlink() {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "symlinks are not permitted in Worker deploy bundles",
            ));
        }
        if file_type.is_dir() {
            collect_js_modules(project_root, &path, modules, total_bytes, max_total)?;
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let lower = name_str.to_ascii_lowercase();
        if !matches!(
            Path::new(&lower).extension().and_then(|e| e.to_str()),
            Some("js" | "mjs" | "cjs" | "json" | "wasm" | "txt")
        ) {
            continue;
        }
        if name_str == "package.json" || name_str == "package-lock.json" {
            continue;
        }
        if modules.len() >= MAX_SOURCE_MODULES {
            return Err(PlatformError::new(
                ErrorCode::BundleTooLarge,
                "Worker bundle exceeds maximum module count",
            ));
        }
        let bytes = fs::read(&path).map_err(|_| {
            PlatformError::new(ErrorCode::ResourceUnavailable, "failed to read module file")
        })?;
        *total_bytes = total_bytes.saturating_add(bytes.len());
        if *total_bytes > max_total {
            return Err(PlatformError::new(
                ErrorCode::BundleTooLarge,
                "Worker bundle exceeds maximum total module bytes",
            ));
        }
        let rel = path
            .strip_prefix(project_root)
            .map_err(|_| PlatformError::new(ErrorCode::ConfigInvalid, "module path outside root"))?
            .to_str()
            .ok_or_else(|| {
                PlatformError::new(ErrorCode::ConfigInvalid, "module path is not UTF-8")
            })?
            .replace('\\', "/");
        modules.push(ModuleInput {
            module_type: module_type_for_path(&rel),
            name: rel,
            bytes,
        });
    }
    Ok(())
}

pub(crate) fn copy_dir_regular_only(src: &Path, dst: &Path) -> Result<(), PlatformError> {
    fs::create_dir_all(dst).map_err(|_| {
        PlatformError::new(
            ErrorCode::ResourceUnavailable,
            "failed to create isolated build directory",
        )
    })?;
    for entry in fs::read_dir(src)
        .map_err(|_| PlatformError::new(ErrorCode::ResourceUnavailable, "failed to read source"))?
    {
        let entry = entry.map_err(|_| {
            PlatformError::new(ErrorCode::ResourceUnavailable, "failed to traverse source")
        })?;
        let file_type = entry.file_type().map_err(|_| {
            PlatformError::new(
                ErrorCode::ResourceUnavailable,
                "failed to inspect source entry",
            )
        })?;
        if file_type.is_symlink() {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "symlinks are forbidden in isolated build workspace",
            ));
        }
        let dest_path: PathBuf = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_regular_only(&entry.path(), &dest_path)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), &dest_path).map_err(|_| {
                PlatformError::new(
                    ErrorCode::ResourceUnavailable,
                    "failed to copy source file into build workspace",
                )
            })?;
        }
    }
    Ok(())
}

fn normalize_module_rel(raw: &str) -> Result<String, PlatformError> {
    let trimmed = raw.trim().trim_start_matches("./");
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.split('/').any(|seg| seg.is_empty() || seg == "..")
    {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "invalid Worker main module path",
        ));
    }
    Ok(trimmed.to_owned())
}

fn collect_asset_bundle(
    project_dir: &Path,
    assets_dir_rel: &str,
    inspection: &StaticProjectInspection,
) -> Result<AssetBundle, PlatformError> {
    if assets_dir_rel.is_empty()
        || assets_dir_rel.starts_with('/')
        || assets_dir_rel.contains('\\')
        || assets_dir_rel.bytes().any(|b| b == 0)
        || assets_dir_rel.split('/').any(|seg| seg == "..")
    {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "assets.directory must be a relative path without traversal",
        ));
    }
    let root = project_dir.join(assets_dir_rel);
    let root_meta = fs::symlink_metadata(&root).map_err(|_| {
        PlatformError::new(
            ErrorCode::ResourceNotFound,
            "declared assets.directory does not exist",
        )
    })?;
    if !root_meta.is_dir() || open_compute_host::is_reparse_point(&root_meta) {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "assets.directory must be a regular directory",
        ));
    }

    let mut entries = Vec::new();
    let mut total_bytes = 0_u64;
    walk_assets_dir(&root, &root, &mut entries, &mut total_bytes)?;
    entries.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    if entries.is_empty() {
        return Err(PlatformError::new(
            ErrorCode::AssetManifestInvalid,
            "assets.directory contains no deployable static files",
        ));
    }
    Ok(AssetBundle {
        binding: inspection.assets_binding.clone(),
        html_handling: inspection.assets_html_handling.clone(),
        not_found_handling: inspection.assets_not_found_handling.clone(),
        run_worker_first: inspection.assets_run_worker_first.clone(),
        entries,
    })
}

fn walk_assets_dir(
    root: &Path,
    dir: &Path,
    out: &mut Vec<CollectedAsset>,
    total_bytes: &mut u64,
) -> Result<(), PlatformError> {
    let mut entries = fs::read_dir(dir)
        .map_err(|_| PlatformError::new(ErrorCode::ResourceUnavailable, "cannot read assets dir"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| {
            PlatformError::new(
                ErrorCode::ResourceUnavailable,
                "cannot enumerate assets dir",
            )
        })?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let file_type = entry.file_type().map_err(|_| {
            PlatformError::new(ErrorCode::ResourceUnavailable, "cannot stat asset entry")
        })?;
        if file_type.is_symlink() {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "symlinks are not permitted in static assets directory",
            ));
        }
        if file_type.is_dir() {
            walk_assets_dir(root, &path, out, total_bytes)?;
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .map_err(|_| PlatformError::new(ErrorCode::ConfigInvalid, "asset path outside root"))?
            .to_str()
            .ok_or_else(|| PlatformError::new(ErrorCode::ConfigInvalid, "asset path is not UTF-8"))?
            .replace('\\', "/");
        if matches!(rel.as_str(), "_headers" | "_redirects") {
            return Err(PlatformError::new(
                ErrorCode::AssetConfigUnsupported,
                "Static Assets _headers and _redirects are not supported by this release",
            ));
        }
        let asset_path = format!("/{rel}");
        validate_asset_path(&asset_path)?;
        if out.len() >= MAX_ASSET_FILES {
            return Err(PlatformError::new(
                ErrorCode::BundleTooLarge,
                "static assets directory exceeds maximum file count",
            ));
        }
        let meta = fs::symlink_metadata(&path).map_err(|_| {
            PlatformError::new(ErrorCode::ResourceUnavailable, "cannot stat asset file")
        })?;
        if meta.len() > MAX_ASSET_FILE_BYTES {
            return Err(PlatformError::new(
                ErrorCode::BundleTooLarge,
                "static asset exceeds maximum single-file byte limit",
            ));
        }
        *total_bytes = total_bytes.saturating_add(meta.len());
        if *total_bytes > MAX_ASSET_TOTAL_BYTES {
            return Err(PlatformError::new(
                ErrorCode::BundleTooLarge,
                "static assets exceed maximum total byte limit",
            ));
        }
        let bytes = fs::read(&path).map_err(|_| {
            PlatformError::new(ErrorCode::ResourceUnavailable, "failed to read asset file")
        })?;
        let sha256: [u8; 32] = Sha256::digest(&bytes).into();
        let ext = rel
            .rsplit('/')
            .next()
            .unwrap_or("")
            .rfind('.')
            .filter(|offset| *offset > 0)
            .map_or("", |offset| {
                let name = rel.rsplit('/').next().unwrap_or("");
                &name[offset + 1..]
            });
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let mut hasher = blake3::Hasher::new();
        hasher.update(encoded.as_bytes());
        hasher.update(ext.as_bytes());
        let wrangler_hash = hasher.finalize().to_hex()[..32].to_owned();
        let size = u64::try_from(bytes.len())
            .map_err(|_| PlatformError::new(ErrorCode::BundleTooLarge, "asset size overflow"))?;
        out.push(CollectedAsset {
            path: asset_path,
            bytes,
            sha256,
            wrangler_hash,
            size,
            content_type: content_type_for_extension(ext).to_owned(),
        });
    }
    Ok(())
}

fn content_type_for_extension(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "wasm" => "application/wasm",
        "txt" | "md" => "text/plain; charset=utf-8",
        "xml" => "application/xml",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

fn module_type_for_path(path: &str) -> ModuleType {
    match Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("cjs") => ModuleType::CommonJsModule,
        Some("json") => ModuleType::Json,
        Some("wasm") => ModuleType::Wasm,
        Some("txt") => ModuleType::Text,
        _ => ModuleType::EsModule,
    }
}
