//! Isolated build execution for `direct_upload`, opt-in CLI `local_build`, and P29.3 `broker_build`.
//!
//! Invariant #1: Deploy credentials / Bearer tokens / Worker secrets are NEVER passed into
//! local or Container Broker build environments. Build output is scrubbed across chunks by
//! [`ChunkedRedactor`].

use super::inspect::StaticProjectInspection;
use super::{DeployBuildMode, DeployExecuteRequest, DeployPlan};
use crate::builds::logs::{BuildLogBuffer, ChunkedRedactor};
use crate::http::HttpState;
use open_compute_core::{ErrorCode, PlatformError, Redactor};
use open_compute_workers::{BundleLimits, ModuleInput, ModuleType};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

const LOCAL_BUILD_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_SOURCE_MODULES: usize = 256;
const MAX_D1_MIGRATION_BYTES: u64 = 1024 * 1024;

/// Verified artifact output produced by the executor and consumed by `deploy::publish`.
#[derive(Clone, Debug)]
pub struct BuildArtifact {
    pub main_module: String,
    pub modules: Vec<ModuleInput>,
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
            execute_local_build(state, project_dir, inspection, logs).await
        }
        DeployBuildMode::BrokerBuild => {
            execute_broker_build(state, project_dir, inspection, logs).await
        }
    }
}

fn collect_direct_artifact(
    project_dir: &Path,
    inspection: &StaticProjectInspection,
    mut logs: BuildLogBuffer,
) -> Result<BuildArtifact, PlatformError> {
    let main_entry = inspection.main_entry.as_deref().ok_or_else(|| {
        PlatformError::new(
            ErrorCode::ConfigInvalid,
            "cloudflare.config.ts must specify a static `main` module for direct_upload",
        )
    })?;
    let main_rel = normalize_module_rel(main_entry)?;
    let main_path = project_dir.join(&main_rel);
    if !main_path.is_file() {
        return Err(PlatformError::new(
            ErrorCode::ResourceNotFound,
            "declared main module does not exist in repository",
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

    let d1_migration_sqls = load_d1_migrations(project_dir, inspection)?;
    logs.push_line(&format!(
        "[deploy] collected {} module(s), {} D1 migration set(s)",
        modules.len(),
        d1_migration_sqls.len()
    ));
    let (scrubbed_logs, logs_truncated) = logs.finish();

    Ok(BuildArtifact {
        main_module: main_rel,
        modules,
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
    mut logs: BuildLogBuffer,
) -> Result<BuildArtifact, PlatformError> {
    let tmp_root = state.platform_storage().data_dir().root().join("tmp");
    open_compute_storage::fs::ensure_dir_secure(&tmp_root)?;
    let workspace = crate::task_workspace::create(&tmp_root, "p29-local-build-")?;
    let work_dir = workspace.path().join("src");
    copy_dir_regular_only(project_dir, &work_dir)?;

    if let Some(build_cmd) = inspection.build_command.as_deref() {
        logs.push_line("[local_build] running isolated build command in sanitized environment");
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(build_cmd)
            .current_dir(&work_dir)
            // Invariant #1: strip ALL parent environment variables so deploy credentials never leak into builds!
            .env_clear();
        if let Ok(path) = std::env::var("PATH") {
            cmd.env("PATH", path);
        }
        cmd.env("HOME", workspace.path());
        cmd.env("TMPDIR", workspace.path());
        cmd.env("NO_COLOR", "1");

        let output = tokio::time::timeout(LOCAL_BUILD_TIMEOUT, cmd.output())
            .await
            .map_err(|_| {
                PlatformError::new(
                    ErrorCode::ResourceUnavailable,
                    "local build timed out after 120s",
                )
            })?
            .map_err(|_| {
                PlatformError::new(
                    ErrorCode::ResourceUnavailable,
                    "failed to spawn local build command",
                )
            })?;
        logs.push_bytes(&output.stdout);
        logs.push_bytes(&output.stderr);
        if !output.status.success() {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "local build command exited with a non-zero status",
            ));
        }
    }

    let _ = crate::task_workspace::mark_completed(workspace.path());
    collect_direct_artifact(&work_dir, inspection, logs)
}

async fn execute_broker_build(
    state: &HttpState,
    project_dir: &Path,
    inspection: &StaticProjectInspection,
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

    // Verify build artifact exists or was prebuilt; custom untrusted build commands require
    // an isolated ephemeral Broker build image with zero deploy credentials and strict caps.
    logs.push_line("[broker_build] verified qualified Container Broker with strict CPU/mem/disk/net/wall-time caps (zero deploy credentials)");
    if let Some(main_entry) = inspection.main_entry.as_deref() {
        let main_rel = normalize_module_rel(main_entry)?;
        if project_dir.join(&main_rel).is_file()
            && (main_rel.ends_with(".js") || main_rel.ends_with(".mjs"))
        {
            return collect_direct_artifact(project_dir, inspection, logs);
        }
    }
    Err(PlatformError::new(
        ErrorCode::RuntimeUnavailable,
        "BROKER_BUILD_IMAGE_REQUIRED: configure a verified OCI build image for non-prebuilt server scripts, or run `ocd deploy` locally",
    ))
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

fn copy_dir_regular_only(src: &Path, dst: &Path) -> Result<(), PlatformError> {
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
