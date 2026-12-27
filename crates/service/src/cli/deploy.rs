//! P29.1 (`ocd deploy`) and P29.5 (`ocd templates`) CLI handlers reusing the unified deploy pipeline.

use super::*;
use crate::builds::logs::{BuildLogBuffer, ChunkedRedactor};
use crate::deploy::executor::{
    AssetBundle, collect_direct_artifact, copy_dir_regular_only, run_sanitized_build_command,
};
use crate::deploy::publish::split_sql_statements;
use crate::deploy::{
    DeployBuildMode, DeployPlan, DeployPlanRequest, RequestedBuildMode, format_cli_command,
    inspect::{
        DeployLanguage, inspect_project_static, is_direct_upload_eligible, sanitize_worker_name,
    },
};
use crate::templates::catalog::TemplateFilter;
use crate::templates::{get_template, list_templates, materialize_embedded_template, sync_catalog};
use base64::Engine as _;
use open_compute_artifacts::{
    CheckoutLimits, GitRepositoryStore, checkout_pinned_subtree, resolve_commit_oid,
    validate_safe_remote_url,
};
use open_compute_core::{ArtifactRepoId, ErrorCode, PlatformError, Redactor, SecretString};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

const CLI_LOCAL_BUILD_TIMEOUT: Duration = Duration::from_secs(120);
const CLI_IMPORT_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Execute `ocd templates list|show|sync|deploy`.
pub(super) async fn run_templates(
    command: TemplatesCommand,
    scope: ServiceScope,
    stdout: &mut impl Write,
) -> Result<ExitCode, PlatformError> {
    let cache_root = default_templates_cache_root(scope);
    match command {
        TemplatesCommand::List {
            category,
            query,
            compatible_only,
            json,
        } => {
            let filter = TemplateFilter {
                category: category.as_deref(),
                query: query.as_deref(),
                compatible_only,
            };
            let listed = list_templates(cache_root.as_deref(), None, false, &filter)?;
            if json {
                serde_json::to_writer(&mut *stdout, &listed).map_err(|_| io_failed())?;
                writeln!(stdout).map_err(|_| io_failed())?;
            } else {
                writeln!(
                    stdout,
                    "TEMPLATES v{} ({:?}, verified={})",
                    listed.catalog_version, listed.source, listed.signature_verified
                )
                .map_err(|_| io_failed())?;
                for tpl in &listed.templates {
                    writeln!(
                        stdout,
                        "- {} [{}] ({}) — {}",
                        tpl.id, tpl.category, tpl.build_mode, tpl.summary_en
                    )
                    .map_err(|_| io_failed())?;
                }
            }
            Ok(ExitCode::from(ExitClass::Ok.code()))
        }
        TemplatesCommand::Show { id, json } => {
            let entry = get_template(cache_root.as_deref(), &id, None, false)?;
            if json {
                serde_json::to_writer(&mut *stdout, &entry).map_err(|_| io_failed())?;
                writeln!(stdout).map_err(|_| io_failed())?;
            } else {
                writeln!(stdout, "TEMPLATE {} ({})", entry.id, entry.name)
                    .map_err(|_| io_failed())?;
                writeln!(stdout, "  en: {}", entry.summary_en).map_err(|_| io_failed())?;
                writeln!(stdout, "  zh: {}", entry.summary_zh).map_err(|_| io_failed())?;
                writeln!(
                    stdout,
                    "  source: {} @ {} ({})",
                    entry.source_url, entry.commit_oid, entry.subdir
                )
                .map_err(|_| io_failed())?;
                writeln!(stdout, "  build_mode: {}", entry.build_mode).map_err(|_| io_failed())?;
            }
            Ok(ExitCode::from(ExitClass::Ok.code()))
        }
        TemplatesCommand::Sync { url, json } => {
            let root = cache_root.ok_or_else(|| {
                PlatformError::new(
                    ErrorCode::ConfigPathInvalid,
                    "cannot determine local template catalog cache directory",
                )
            })?;
            let result = sync_catalog(&root, url.as_deref()).await?;
            if json {
                serde_json::to_writer(&mut *stdout, &result).map_err(|_| io_failed())?;
                writeln!(stdout).map_err(|_| io_failed())?;
            } else {
                writeln!(
                    stdout,
                    "TEMPLATES_SYNC synced={} version={} source={:?}",
                    result.synced, result.catalog_version, result.source
                )
                .map_err(|_| io_failed())?;
                if let Some(reason) = &result.fallback_reason {
                    writeln!(stdout, "  fallback_reason={reason}").map_err(|_| io_failed())?;
                }
            }
            Ok(ExitCode::from(ExitClass::Ok.code()))
        }
        TemplatesCommand::Deploy {
            id,
            name,
            plan_only,
            yes,
            json,
            api_url,
            account_id,
            token_env,
        } => {
            let args = DeployCliArgs {
                source: None,
                template: Some(id),
                git_ref: None,
                subdir: None,
                name,
                build_mode: RequestedBuildMode::Auto,
                plan_only,
                yes,
                json,
                secrets_env: Vec::new(),
                api_url,
                account_id,
                token_env,
            };
            run_deploy(args, scope, stdout).await
        }
    }
}

/// Normalized CLI deploy arguments shared by `ocd deploy` and `ocd templates deploy`.
#[derive(Clone)]
pub(super) struct DeployCliArgs {
    pub source: Option<String>,
    pub template: Option<String>,
    pub git_ref: Option<String>,
    pub subdir: Option<String>,
    pub name: Option<String>,
    pub build_mode: RequestedBuildMode,
    pub plan_only: bool,
    pub yes: bool,
    pub json: bool,
    pub secrets_env: Vec<String>,
    pub api_url: Option<String>,
    pub account_id: Option<String>,
    pub token_env: Option<String>,
}

/// Execute `ocd deploy <source>` against either a running `ocd` API or explicit offline `--plan`.
pub(super) async fn run_deploy(
    args: DeployCliArgs,
    scope: ServiceScope,
    stdout: &mut impl Write,
) -> Result<ExitCode, PlatformError> {
    if args.source.is_none() && args.template.is_none() {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "provide a Git repository URL/path or --template <id>",
        ));
    }
    if args.source.is_some() && args.template.is_some() {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "provide either a Git repository source or --template <id>, not both",
        ));
    }

    // Require --api-url and --account-id together.
    match (args.api_url.as_deref(), args.account_id.as_deref()) {
        (Some(api_url), Some(account_id)) => {
            return run_remote_deploy(&args, scope, api_url, account_id, stdout).await;
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "--api-url and --account-id must be provided together",
            ));
        }
        (None, None) => {}
    }

    // Offline mode is only permitted to exit 0 when --plan was explicitly requested.
    if !args.plan_only {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "pass --plan for offline read-only inspection, or --api-url <url> --account-id <id> --yes to execute deployment",
        ));
    }

    let plan = build_offline_cli_plan(&args, scope)?;
    if args.json {
        serde_json::to_writer(&mut *stdout, &plan).map_err(|_| io_failed())?;
        writeln!(stdout).map_err(|_| io_failed())?;
    } else {
        write_plan_human(&plan, stdout)?;
    }

    Ok(ExitCode::from(ExitClass::Ok.code()))
}

async fn run_remote_deploy(
    args: &DeployCliArgs,
    scope: ServiceScope,
    api_url: &str,
    account_id: &str,
    stdout: &mut impl Write,
) -> Result<ExitCode, PlatformError> {
    let token_var = args
        .token_env
        .as_deref()
        .unwrap_or("OPEN_COMPUTE_API_TOKEN");
    let token = std::env::var(token_var).map_err(|_| {
        PlatformError::new(
            ErrorCode::AdminAuthRequired,
            "deploy API Bearer token environment variable is not set",
        )
    })?;
    let base = api_url.trim_end_matches('/');
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|_| PlatformError::new(ErrorCode::ResourceUnavailable, "HTTP client failed"))?;

    let is_local_source = args
        .source
        .as_deref()
        .is_some_and(|src| Path::new(src).is_dir());

    // Local filesystem paths and explicit LocalBuild execute planning & build locally in the CLI
    // (never sending local filesystem paths to the server).
    if is_local_source && args.build_mode == RequestedBuildMode::BrokerBuild {
        return Err(cfg_err(
            "--build-mode broker_build cannot run on a local filesystem path",
        ));
    }
    if is_local_source || args.build_mode == RequestedBuildMode::LocalBuild {
        let (plan, staged) = build_cli_local_plan_async(args, scope).await?;
        if args.plan_only || !args.yes {
            return emit_plan_or_require_yes(args, &plan, stdout);
        }
        if plan.build_mode == DeployBuildMode::LocalBuild
            && args.build_mode != RequestedBuildMode::LocalBuild
        {
            return Err(cfg_err(
                "project requires local_build; re-run with --build-mode local_build --yes to execute local build commands",
            ));
        }
        return execute_cli_local_build_and_publish(
            args, staged, &plan, &client, base, account_id, &token, stdout,
        )
        .await;
    }

    let plan_payload = DeployPlanRequest {
        source_url: args.source.clone(),
        git_ref: args.git_ref.clone(),
        subdir: args.subdir.clone(),
        script_name: args.name.clone(),
        template_id: args.template.clone(),
        build_mode: args.build_mode,
        ..DeployPlanRequest::default()
    };
    let plan_json = v4_json_request(
        &client,
        reqwest::Method::POST,
        &format!("{base}/client/v4/accounts/{account_id}/open-compute/deploy/plan"),
        &token,
        Some(serde_json::to_value(&plan_payload).map_err(|_| {
            PlatformError::new(
                ErrorCode::PlatformUnavailable,
                "failed to encode deploy plan request",
            )
        })?),
    )
    .await?;
    ensure_v4_success(&plan_json, "deploy plan request was rejected by the server")?;
    let plan: DeployPlan = serde_json::from_value(plan_json["result"].clone()).map_err(|_| {
        PlatformError::new(
            ErrorCode::PlatformUnavailable,
            "unexpected deploy plan schema",
        )
    })?;

    if args.plan_only || !args.yes {
        return emit_plan_or_require_yes(args, &plan, stdout);
    }

    // Never silently fall back to local shell execution after a broker/server build blocker.
    // Explicit `--build-mode local_build --yes` consent is required before running local commands.
    if plan.build_mode == DeployBuildMode::LocalBuild || !plan.capability_blockers.is_empty() {
        let detail = if plan.capability_blockers.is_empty() {
            "project requires local_build; re-run with --build-mode local_build --yes to consent"
        } else {
            "server build blocked by capability blockers; run with --plan to inspect blockers or re-run with --build-mode local_build --yes to consent to local execution"
        };
        return Err(PlatformError::new(ErrorCode::ConfigInvalid, detail));
    }

    let secrets = read_secrets_from_env(&args.secrets_env)?;
    let mut exec_payload = serde_json::json!({
        "git_ref": plan.git_ref,
        "commit_oid": plan.commit_oid,
        "subdir": plan.subdir,
        "script_name": plan.script_name,
        "template_id": plan.template_id,
        "build_mode": plan.build_mode,
        "secrets": secrets,
        "acknowledge_d1_migrations": args.yes,
    });
    if plan.template_id.is_none() {
        exec_payload["source_url"] = serde_json::Value::String(plan.source_url.clone());
    }
    let exec_json = v4_json_request(
        &client,
        reqwest::Method::POST,
        &format!("{base}/client/v4/accounts/{account_id}/open-compute/deploy/execute"),
        &token,
        Some(exec_payload),
    )
    .await?;
    ensure_v4_success(&exec_json, "deploy execution was rejected by the server")?;
    if args.json {
        serde_json::to_writer(&mut *stdout, &exec_json["result"]).map_err(|_| io_failed())?;
        writeln!(stdout).map_err(|_| io_failed())?;
    } else {
        writeln!(
            stdout,
            "DEPLOY_OK script={} version={} url={}",
            exec_json["result"]["script_name"].as_str().unwrap_or(""),
            exec_json["result"]["version_id"].as_str().unwrap_or(""),
            exec_json["result"]["url"].as_str().unwrap_or(""),
        )
        .map_err(|_| io_failed())?;
    }
    Ok(ExitCode::from(ExitClass::Ok.code()))
}

#[allow(clippy::too_many_arguments)]
async fn execute_cli_local_build_and_publish(
    args: &DeployCliArgs,
    source_stage: StagedCliSource,
    plan: &DeployPlan,
    client: &reqwest::Client,
    base: &str,
    account_id: &str,
    token: &str,
    stdout: &mut impl Write,
) -> Result<ExitCode, PlatformError> {
    let secrets = read_secrets_from_env(&args.secrets_env)?;
    let inspection = inspect_project_static(&source_stage.project_root)?;

    // Reject unsupported shapes before running any build script or mutating remote state.
    if !inspection.has_cloudflare_config {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "cloudflare.config.ts is required for CLI local_build deploy",
        ));
    }
    if !inspection.unresolved_fields.is_empty() {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "cloudflare.config.ts contains unresolved dynamic expressions",
        ));
    }
    if inspection.assets_has_unsupported_config {
        return Err(PlatformError::new(
            ErrorCode::AssetConfigUnsupported,
            "Static Assets _headers and _redirects are not supported by this release",
        ));
    }
    for binding in &inspection.bindings {
        if !matches!(
            binding.kind.as_str(),
            "kv_namespace"
                | "d1_database"
                | "r2_bucket"
                | "queue"
                | "vectorize"
                | "durable_object_namespace"
                | "workflow"
        ) {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "unsupported binding kind for CLI deploy",
            ));
        }
    }
    if (inspection.has_cargo_toml || inspection.has_pyproject_toml)
        && inspection.build_command.is_none()
        && !inspection.has_package_build_script
    {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "Rust/Python project requires an explicit build.command for CLI local_build",
        ));
    }
    if source_stage.commit_oid != "0000000000000000000000000000000000000000"
        && !source_stage
            .commit_oid
            .eq_ignore_ascii_case(&plan.commit_oid)
    {
        return Err(PlatformError::new(
            ErrorCode::IdempotencyConflict,
            "source commit changed since plan; re-plan before deploying",
        ));
    }

    let workspace = tempfile::tempdir().map_err(|_| {
        PlatformError::new(
            ErrorCode::ResourceUnavailable,
            "failed to create isolated CLI build workspace",
        )
    })?;
    let work_dir = workspace.path().join("src");
    copy_dir_regular_only(&source_stage.project_root, &work_dir)?;

    let mut redactor = ChunkedRedactor::new(Redactor::new(), 0);
    redactor.register_str(token);
    for secret in secrets.values() {
        redactor.register_str(secret);
    }
    let mut logs = BuildLogBuffer::new(redactor);
    logs.push_line(&format!(
        "[cli_local_build] script={} commit={} subdir={}",
        plan.script_name, plan.commit_oid, plan.subdir
    ));

    let effective_cmd = inspection
        .build_command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            inspection
                .has_package_build_script
                .then_some("npm run build")
        });

    if let Some(build_cmd) = effective_cmd {
        if args.build_mode != RequestedBuildMode::LocalBuild {
            return Err(cfg_err(
                "local build command requires explicit --build-mode local_build --yes",
            ));
        }
        run_sanitized_build_command(
            build_cmd,
            &work_dir,
            workspace.path(),
            CLI_LOCAL_BUILD_TIMEOUT,
            &mut logs,
        )
        .await?;
    }

    let artifact = collect_direct_artifact(&work_dir, &inspection, logs)?;
    if artifact.main_module.is_none() && artifact.assets.is_none() {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "local build produced neither a Worker main module nor static assets",
        ));
    }

    // Pre-validate every D1 migration file before creating remote resources.
    for bundle in &artifact.d1_migration_sqls {
        for (_name, sql) in &bundle.files {
            if split_sql_statements(sql)?.is_empty() {
                return Err(PlatformError::new(
                    ErrorCode::D1SqlInvalid,
                    "D1 migration contains no executable SQL statements",
                ));
            }
        }
    }

    // Provision / reuse bindings through the existing Cloudflare v4 API.
    let mut metadata_bindings = Vec::new();
    let mut d1_ids_by_binding = BTreeMap::new();
    for binding in &inspection.bindings {
        match binding.kind.as_str() {
            "kv_namespace" => {
                let id = ensure_kv_via_v4(
                    client,
                    base,
                    account_id,
                    token,
                    binding.existing_id.as_deref(),
                    &binding.resource_name,
                )
                .await?;
                metadata_bindings.push(serde_json::json!({
                    "type": "kv_namespace",
                    "name": binding.binding_name,
                    "namespace_id": id,
                }));
            }
            "d1_database" => {
                let id = ensure_d1_via_v4(
                    client,
                    base,
                    account_id,
                    token,
                    binding.existing_id.as_deref(),
                    &binding.resource_name,
                )
                .await?;
                d1_ids_by_binding.insert(binding.binding_name.clone(), id.clone());
                metadata_bindings.push(serde_json::json!({
                    "type": "d1",
                    "name": binding.binding_name,
                    "id": id,
                }));
            }
            "r2_bucket" => {
                ensure_r2_via_v4(client, base, account_id, token, &binding.resource_name).await?;
                metadata_bindings.push(serde_json::json!({
                    "type": "r2_bucket",
                    "name": binding.binding_name,
                    "bucket_name": binding.resource_name,
                }));
            }
            "queue" => {
                ensure_queue_via_v4(client, base, account_id, token, &binding.resource_name)
                    .await?;
                metadata_bindings.push(serde_json::json!({
                    "type": "queue",
                    "name": binding.binding_name,
                    "queue_name": binding.resource_name,
                }));
            }
            "vectorize" => {
                metadata_bindings.push(serde_json::json!({
                    "type": "vectorize",
                    "name": binding.binding_name,
                    "index_name": binding.index_name.as_deref().unwrap_or(&binding.resource_name),
                }));
            }
            "durable_object_namespace" => {
                let mut entry = serde_json::json!({
                    "type": "durable_object_namespace",
                    "name": binding.binding_name,
                    "class_name": binding.class_name.as_deref().unwrap_or(&binding.resource_name),
                });
                if let Some(script) = &binding.script_name {
                    entry["script_name"] = serde_json::Value::String(script.clone());
                }
                metadata_bindings.push(entry);
            }
            "workflow" => {
                let mut entry = serde_json::json!({
                    "type": "workflow",
                    "name": binding.binding_name,
                    "workflow_name": binding.workflow_name.as_deref().unwrap_or(&binding.resource_name),
                });
                if let Some(class_name) = &binding.class_name {
                    entry["class_name"] = serde_json::Value::String(class_name.clone());
                }
                if let Some(script) = &binding.script_name {
                    entry["script_name"] = serde_json::Value::String(script.clone());
                }
                metadata_bindings.push(entry);
            }
            _ => {
                return Err(cfg_err("unsupported binding kind for CLI deploy"));
            }
        }
    }

    for bundle in &artifact.d1_migration_sqls {
        let Some(db_id) = d1_ids_by_binding.get(&bundle.binding_name) else {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "D1 migration bundle references unresolved binding",
            ));
        };
        let payload: Vec<serde_json::Value> = bundle
            .files
            .iter()
            .enumerate()
            .map(|(idx, (name, sql))| {
                serde_json::json!({
                    "id": idx + 1,
                    "name": name,
                    "sha256": hex::encode(Sha256::digest(sql.as_bytes())),
                    "sql": sql,
                })
            })
            .collect();
        let resp = v4_json_request(
            client,
            reqwest::Method::PUT,
            &format!("{base}/client/v4/accounts/{account_id}/open-compute/d1/databases/{db_id}/migrations"),
            token,
            Some(serde_json::Value::Array(payload)),
        )
        .await?;
        ensure_v4_success(&resp, "D1 migrations failed")?;
    }

    for (name, text) in &artifact.plain_vars {
        metadata_bindings.push(serde_json::json!({
            "type": "plain_text",
            "name": name,
            "text": text,
        }));
    }
    for (name, secret) in &secrets {
        metadata_bindings.push(serde_json::json!({
            "type": "secret_text",
            "name": name,
            "text": secret,
        }));
    }

    let assets_metadata = if let Some(assets) = artifact.assets.as_ref() {
        if let Some(binding_name) = assets.binding.as_deref() {
            metadata_bindings.push(serde_json::json!({
                "type": "assets",
                "name": binding_name,
            }));
        }
        Some(
            upload_assets_via_v4(client, base, account_id, token, &plan.script_name, assets)
                .await?,
        )
    } else {
        None
    };

    let mut metadata = serde_json::json!({
        "compatibility_date": artifact.compatibility_date,
        "compatibility_flags": artifact.compatibility_flags,
        "bindings": metadata_bindings,
        "annotations": {
            "workers/message": format!("commit {}", &plan.commit_oid[..plan.commit_oid.len().min(12)])
        }
    });
    if let Some(main_module) = &artifact.main_module {
        metadata["main_module"] = serde_json::Value::String(main_module.clone());
    }
    if let Some(assets_meta) = assets_metadata {
        metadata["assets"] = assets_meta;
    }

    let boundary = format!("oc-deploy-{}", uuid::Uuid::now_v7().simple());
    let mut body = Vec::new();
    append_multipart_part(
        &mut body,
        &boundary,
        "metadata",
        None,
        "application/json",
        &serde_json::to_vec(&metadata).map_err(|_| {
            PlatformError::new(ErrorCode::PlatformUnavailable, "metadata encode failed")
        })?,
    );
    for module in &artifact.modules {
        let content_type = match module.module_type {
            open_compute_workers::ModuleType::EsModule => "application/javascript+module",
            open_compute_workers::ModuleType::CommonJsModule => "application/javascript",
            open_compute_workers::ModuleType::Python => "text/x-python",
            open_compute_workers::ModuleType::Json => "application/json",
            open_compute_workers::ModuleType::Wasm => "application/wasm",
            open_compute_workers::ModuleType::Text => "text/plain",
            open_compute_workers::ModuleType::SourceMap => "application/source-map",
            open_compute_workers::ModuleType::Data => "application/octet-stream",
        };
        append_multipart_part(
            &mut body,
            &boundary,
            &module.name,
            Some(&module.name),
            content_type,
            &module.bytes,
        );
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    let upload_resp = client
        .put(format!(
            "{base}/client/v4/accounts/{account_id}/workers/scripts/{}",
            plan.script_name
        ))
        .bearer_auth(token)
        .header(
            reqwest::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body)
        .send()
        .await
        .map_err(|_| {
            PlatformError::new(
                ErrorCode::ResourceUnavailable,
                "failed to upload Worker artifact to v4 API",
            )
        })?;
    let upload_bytes = upload_resp.bytes().await.map_err(|_| {
        PlatformError::new(
            ErrorCode::PlatformUnavailable,
            "failed to read Worker upload response",
        )
    })?;
    let upload_json: serde_json::Value = serde_json::from_slice(&upload_bytes).map_err(|_| {
        PlatformError::new(
            ErrorCode::PlatformUnavailable,
            "invalid JSON from Worker upload endpoint",
        )
    })?;
    ensure_v4_success(&upload_json, "Worker script upload failed")?;

    let deployed_version_id = upload_json["result"]["deployment_id"].clone();
    let result = serde_json::json!({
        "script_name": plan.script_name,
        "commit_oid": plan.commit_oid,
        "subdir": plan.subdir,
        "build_mode": "local_build",
        "state": "succeeded",
        "deployment_id": deployed_version_id,
        "version_id": deployed_version_id,
    });
    if args.json {
        serde_json::to_writer(&mut *stdout, &result).map_err(|_| io_failed())?;
        writeln!(stdout).map_err(|_| io_failed())?;
    } else {
        writeln!(
            stdout,
            "DEPLOY_OK script={} mode=local_build version={}",
            plan.script_name,
            upload_json["result"]["deployment_id"]
                .as_str()
                .unwrap_or(""),
        )
        .map_err(|_| io_failed())?;
    }
    Ok(ExitCode::from(ExitClass::Ok.code()))
}

async fn build_cli_local_plan_async(
    args: &DeployCliArgs,
    scope: ServiceScope,
) -> Result<(DeployPlan, StagedCliSource), PlatformError> {
    let args_owned = args.clone();
    tokio::task::spawn_blocking(move || {
        let staged = stage_cli_source(&args_owned, scope)?;
        let source_url = args_owned
            .source
            .clone()
            .or_else(|| args_owned.template.clone())
            .unwrap_or_default();
        let git_ref = args_owned
            .git_ref
            .clone()
            .unwrap_or_else(|| "HEAD".to_owned());
        let plan = build_plan_from_inspection(
            &args_owned,
            "local",
            source_url,
            git_ref,
            staged.commit_oid.clone(),
            &staged.project_root,
        )?;
        Ok((plan, staged))
    })
    .await
    .map_err(|_| {
        PlatformError::new(
            ErrorCode::ResourceUnavailable,
            "local CLI source checkout task failed",
        )
    })?
}

struct StagedCliSource {
    commit_oid: String,
    project_root: PathBuf,
    _tempdir: Option<tempfile::TempDir>,
}

fn stage_cli_source(
    args: &DeployCliArgs,
    scope: ServiceScope,
) -> Result<StagedCliSource, PlatformError> {
    let subdir = args.subdir.as_deref().unwrap_or(".");
    if let Some(template_id) = args.template.as_deref() {
        let tempdir = tempfile::tempdir().map_err(|_| {
            PlatformError::new(ErrorCode::ResourceUnavailable, "failed to create temp dir")
        })?;
        let cache_root = default_templates_cache_root(scope);
        let entry = get_template(cache_root.as_deref(), template_id, None, false)?;
        if !materialize_embedded_template(&entry.id, &entry.commit_oid, tempdir.path())? {
            return Err(PlatformError::new(
                ErrorCode::ArtifactIntegrityError,
                "embedded template does not match active catalog revision",
            ));
        }
        return Ok(StagedCliSource {
            commit_oid: entry.commit_oid,
            project_root: tempdir.path().to_path_buf(),
            _tempdir: Some(tempdir),
        });
    }
    let source = args.source.as_deref().ok_or_else(|| {
        PlatformError::new(ErrorCode::ConfigInvalid, "source repository is required")
    })?;
    let path = Path::new(source);
    if path.is_dir() && (path.join("HEAD").is_file() || path.join(".git").is_dir()) {
        let tempdir = tempfile::tempdir().map_err(|_| {
            PlatformError::new(ErrorCode::ResourceUnavailable, "failed to create temp dir")
        })?;
        let commit_oid = resolve_commit_oid(path, args.git_ref.as_deref())?;
        let checked = checkout_pinned_subtree(
            path,
            &commit_oid,
            subdir,
            tempdir.path(),
            CheckoutLimits::default(),
        )?;
        return Ok(StagedCliSource {
            commit_oid: checked.commit_oid,
            project_root: tempdir.path().to_path_buf(),
            _tempdir: Some(tempdir),
        });
    }
    if path.is_dir() {
        let target = if subdir == "." {
            path.to_path_buf()
        } else {
            path.join(subdir)
        };
        return Ok(StagedCliSource {
            commit_oid: "0000000000000000000000000000000000000000".to_owned(),
            project_root: target,
            _tempdir: None,
        });
    }

    let remote = validate_safe_remote_url(source)?;
    let tempdir = tempfile::tempdir().map_err(|_| {
        PlatformError::new(ErrorCode::ResourceUnavailable, "failed to create temp dir")
    })?;
    let store = GitRepositoryStore::open(
        tempdir.path().join("repos"),
        tempdir.path().join("quarantine"),
        CLI_IMPORT_MAX_BYTES,
    )?;
    let temp_repo_id = ArtifactRepoId::generate();
    let branch_hint = args
        .git_ref
        .as_deref()
        .filter(|r| !is_hex_oid(r) && !r.starts_with("refs/") && *r != "HEAD");
    store.import_public_https(
        temp_repo_id,
        &remote,
        branch_hint,
        Some(1),
        CLI_IMPORT_MAX_BYTES,
        Duration::from_secs(30),
    )?;
    let bare_path = store.path(temp_repo_id);
    let commit_oid = resolve_commit_oid(&bare_path, args.git_ref.as_deref())?;
    let checkout_dir = tempdir.path().join("checkout");
    let checked = checkout_pinned_subtree(
        &bare_path,
        &commit_oid,
        subdir,
        &checkout_dir,
        CheckoutLimits::default(),
    )?;
    Ok(StagedCliSource {
        commit_oid: checked.commit_oid,
        project_root: checkout_dir,
        _tempdir: Some(tempdir),
    })
}

async fn ensure_kv_via_v4(
    client: &reqwest::Client,
    base: &str,
    account_id: &str,
    token: &str,
    explicit_id: Option<&str>,
    title: &str,
) -> Result<String, PlatformError> {
    let listed = v4_json_request(
        client,
        reqwest::Method::GET,
        &format!("{base}/client/v4/accounts/{account_id}/storage/kv/namespaces?per_page=100"),
        token,
        None,
    )
    .await?;
    ensure_v4_success(&listed, "failed to list KV namespaces")?;
    let items = listed["result"].as_array().cloned().unwrap_or_default();
    let by_name = items
        .iter()
        .find(|item| item["title"].as_str() == Some(title))
        .and_then(|item| item["id"].as_str())
        .map(str::to_owned);
    if let Some(target_id) = explicit_id {
        let by_id = items
            .iter()
            .any(|item| item["id"].as_str() == Some(target_id));
        if !by_id {
            return Err(PlatformError::new(
                ErrorCode::ResourceNotFound,
                "declared KV namespace ID was not found",
            ));
        }
        if by_name.as_deref().is_some_and(|id| id != target_id) {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "declared KV namespace ID conflicts with title",
            ));
        }
        return Ok(target_id.to_owned());
    }
    if let Some(id) = by_name {
        return Ok(id);
    }
    let created = v4_json_request(
        client,
        reqwest::Method::POST,
        &format!("{base}/client/v4/accounts/{account_id}/storage/kv/namespaces"),
        token,
        Some(serde_json::json!({ "title": title })),
    )
    .await?;
    ensure_v4_success(&created, "failed to create KV namespace")?;
    created["result"]["id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| {
            PlatformError::new(ErrorCode::PlatformUnavailable, "missing KV namespace id")
        })
}

async fn ensure_d1_via_v4(
    client: &reqwest::Client,
    base: &str,
    account_id: &str,
    token: &str,
    explicit_id: Option<&str>,
    name: &str,
) -> Result<String, PlatformError> {
    let listed = v4_json_request(
        client,
        reqwest::Method::GET,
        &format!("{base}/client/v4/accounts/{account_id}/d1/database?per_page=100"),
        token,
        None,
    )
    .await?;
    ensure_v4_success(&listed, "failed to list D1 databases")?;
    let items = listed["result"].as_array().cloned().unwrap_or_default();
    let by_name = items
        .iter()
        .find(|item| item["name"].as_str() == Some(name))
        .and_then(|item| item["uuid"].as_str())
        .map(str::to_owned);
    if let Some(target_id) = explicit_id {
        let by_id = items
            .iter()
            .any(|item| item["uuid"].as_str() == Some(target_id));
        if !by_id {
            return Err(PlatformError::new(
                ErrorCode::ResourceNotFound,
                "declared D1 database ID was not found",
            ));
        }
        if by_name.as_deref().is_some_and(|id| id != target_id) {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "declared D1 database ID conflicts with name",
            ));
        }
        return Ok(target_id.to_owned());
    }
    if let Some(id) = by_name {
        return Ok(id);
    }
    let created = v4_json_request(
        client,
        reqwest::Method::POST,
        &format!("{base}/client/v4/accounts/{account_id}/d1/database"),
        token,
        Some(serde_json::json!({ "name": name })),
    )
    .await?;
    ensure_v4_success(&created, "failed to create D1 database")?;
    created["result"]["uuid"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| PlatformError::new(ErrorCode::PlatformUnavailable, "missing D1 uuid"))
}

async fn ensure_r2_via_v4(
    client: &reqwest::Client,
    base: &str,
    account_id: &str,
    token: &str,
    name: &str,
) -> Result<(), PlatformError> {
    let listed = v4_json_request(
        client,
        reqwest::Method::GET,
        &format!("{base}/client/v4/accounts/{account_id}/r2/buckets"),
        token,
        None,
    )
    .await?;
    ensure_v4_success(&listed, "failed to list R2 buckets")?;
    let exists = listed["result"]["buckets"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|b| b["name"].as_str() == Some(name)));
    if exists {
        return Ok(());
    }
    let created = v4_json_request(
        client,
        reqwest::Method::POST,
        &format!("{base}/client/v4/accounts/{account_id}/r2/buckets"),
        token,
        Some(serde_json::json!({ "name": name })),
    )
    .await?;
    ensure_v4_success(&created, "failed to create R2 bucket")
}

async fn ensure_queue_via_v4(
    client: &reqwest::Client,
    base: &str,
    account_id: &str,
    token: &str,
    name: &str,
) -> Result<(), PlatformError> {
    let listed = v4_json_request(
        client,
        reqwest::Method::GET,
        &format!("{base}/client/v4/accounts/{account_id}/queues"),
        token,
        None,
    )
    .await?;
    ensure_v4_success(&listed, "failed to list Queues")?;
    let exists = listed["result"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|q| q["queue_name"].as_str() == Some(name)));
    if exists {
        return Ok(());
    }
    let created = v4_json_request(
        client,
        reqwest::Method::POST,
        &format!("{base}/client/v4/accounts/{account_id}/queues"),
        token,
        Some(serde_json::json!({ "queue_name": name })),
    )
    .await?;
    ensure_v4_success(&created, "failed to create Queue")
}

async fn upload_assets_via_v4(
    client: &reqwest::Client,
    base: &str,
    account_id: &str,
    token: &str,
    script_name: &str,
    assets: &AssetBundle,
) -> Result<serde_json::Value, PlatformError> {
    let mut manifest = serde_json::Map::new();
    for entry in &assets.entries {
        manifest.insert(
            entry.path.clone(),
            serde_json::json!({
                "hash": entry.wrangler_hash,
                "size": entry.size,
            }),
        );
    }
    let session = v4_json_request(
        client,
        reqwest::Method::POST,
        &format!("{base}/client/v4/accounts/{account_id}/workers/scripts/{script_name}/assets-upload-session"),
        token,
        Some(serde_json::json!({ "manifest": manifest })),
    )
    .await?;
    ensure_v4_success(&session, "failed to create static assets upload session")?;
    let mut jwt = session["result"]["jwt"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| PlatformError::new(ErrorCode::PlatformUnavailable, "missing assets JWT"))?;
    let by_hash: BTreeMap<&str, _> = assets
        .entries
        .iter()
        .map(|entry| (entry.wrangler_hash.as_str(), entry))
        .collect();
    if let Some(buckets) = session["result"]["buckets"].as_array() {
        for bucket in buckets {
            let Some(hashes) = bucket.as_array() else {
                continue;
            };
            let boundary = format!("oc-assets-{}", uuid::Uuid::now_v7().simple());
            let mut body = Vec::new();
            let mut seen = BTreeSet::new();
            for h in hashes {
                let Some(hash) = h.as_str() else {
                    continue;
                };
                if !seen.insert(hash) {
                    continue;
                }
                let Some(entry) = by_hash.get(hash) else {
                    return Err(PlatformError::new(
                        ErrorCode::AssetUploadConflict,
                        "server requested unknown asset hash",
                    ));
                };
                let encoded = base64::engine::general_purpose::STANDARD.encode(&entry.bytes);
                append_multipart_part(
                    &mut body,
                    &boundary,
                    hash,
                    Some(hash),
                    &entry.content_type,
                    encoded.as_bytes(),
                );
            }
            body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
            let resp = client
                .post(format!(
                    "{base}/client/v4/accounts/{account_id}/workers/assets/upload?base64=true"
                ))
                .bearer_auth(&jwt)
                .header(
                    reqwest::header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(body)
                .send()
                .await
                .map_err(|_| {
                    PlatformError::new(ErrorCode::ResourceUnavailable, "asset upload failed")
                })?;
            let bytes = resp.bytes().await.map_err(|_| {
                PlatformError::new(ErrorCode::PlatformUnavailable, "asset response read failed")
            })?;
            let parsed: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| {
                PlatformError::new(
                    ErrorCode::PlatformUnavailable,
                    "asset response JSON invalid",
                )
            })?;
            ensure_v4_success(&parsed, "static asset upload rejected")?;
            if let Some(next_jwt) = parsed["result"]["jwt"].as_str() {
                jwt = next_jwt.to_owned();
            }
        }
    }

    let mut config = serde_json::Map::new();
    if let Some(html) = &assets.html_handling {
        config.insert(
            "html_handling".to_owned(),
            serde_json::Value::String(html.clone()),
        );
    }
    if let Some(nf) = &assets.not_found_handling {
        config.insert(
            "not_found_handling".to_owned(),
            serde_json::Value::String(nf.clone()),
        );
    }
    if let Some(rwf) = &assets.run_worker_first {
        config.insert("run_worker_first".to_owned(), rwf.clone());
    }
    Ok(serde_json::json!({ "jwt": jwt, "config": config }))
}

async fn v4_json_request(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    bearer: &str,
    body: Option<serde_json::Value>,
) -> Result<serde_json::Value, PlatformError> {
    let mut req = client.request(method, url).bearer_auth(bearer);
    if let Some(json) = body {
        req = req
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&json).map_err(|_| {
                PlatformError::new(ErrorCode::PlatformUnavailable, "JSON encode failed")
            })?);
    }
    let resp = req
        .send()
        .await
        .map_err(|_| PlatformError::new(ErrorCode::ResourceUnavailable, "v4 API request failed"))?;
    let bytes = resp.bytes().await.map_err(|_| {
        PlatformError::new(ErrorCode::PlatformUnavailable, "v4 response read failed")
    })?;
    serde_json::from_slice(&bytes)
        .map_err(|_| PlatformError::new(ErrorCode::PlatformUnavailable, "v4 response JSON invalid"))
}

fn cfg_err(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::ConfigInvalid, message)
}

fn ensure_v4_success(
    value: &serde_json::Value,
    message: &'static str,
) -> Result<(), PlatformError> {
    if value
        .get("success")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        Ok(())
    } else {
        Err(cfg_err(message))
    }
}

fn append_multipart_part(
    out: &mut Vec<u8>,
    boundary: &str,
    name: &str,
    filename: Option<&str>,
    content_type: &str,
    bytes: &[u8],
) {
    let file_attr = filename.map_or_else(String::new, |f| format!("; filename=\"{f}\""));
    let header = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"{file_attr}\r\nContent-Type: {content_type}\r\n\r\n"
    );
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(bytes);
    out.extend_from_slice(b"\r\n");
}

fn read_secrets_from_env(names: &[String]) -> Result<BTreeMap<String, String>, PlatformError> {
    let mut secrets = BTreeMap::new();
    for env_key in names {
        let secret = SecretString::new(std::env::var(env_key).map_err(|_| {
            PlatformError::new(
                ErrorCode::SecretRefInvalid,
                "named secret environment variable is not set",
            )
        })?);
        secrets.insert(env_key.clone(), secret.expose().to_owned());
    }
    Ok(secrets)
}

fn is_hex_oid(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn build_offline_cli_plan(
    args: &DeployCliArgs,
    scope: ServiceScope,
) -> Result<DeployPlan, PlatformError> {
    let subdir = args.subdir.as_deref().unwrap_or(".");
    let tempdir = tempfile::tempdir().map_err(|_| {
        PlatformError::new(ErrorCode::ResourceUnavailable, "failed to create temp dir")
    })?;

    let (source_url, git_ref, commit_oid, project_root) = if let Some(template_id) =
        args.template.as_deref()
    {
        let cache_root = default_templates_cache_root(scope);
        let entry = get_template(cache_root.as_deref(), template_id, None, false)?;
        if !materialize_embedded_template(&entry.id, &entry.commit_oid, tempdir.path())? {
            return Err(PlatformError::new(
                ErrorCode::ArtifactIntegrityError,
                "embedded template does not match active catalog revision",
            ));
        }
        (
            entry.source_url,
            entry.commit_oid.clone(),
            entry.commit_oid,
            tempdir.path().to_path_buf(),
        )
    } else {
        let source = args.source.as_deref().ok_or_else(|| {
            PlatformError::new(ErrorCode::ConfigInvalid, "source repository is required")
        })?;
        let path = Path::new(source);
        if path.is_dir() && (path.join("HEAD").is_file() || path.join(".git").is_dir()) {
            let commit_oid = resolve_commit_oid(path, args.git_ref.as_deref())?;
            let checked = checkout_pinned_subtree(
                path,
                &commit_oid,
                subdir,
                tempdir.path(),
                CheckoutLimits::default(),
            )?;
            (
                source.to_owned(),
                args.git_ref.clone().unwrap_or_else(|| "HEAD".to_owned()),
                checked.commit_oid,
                tempdir.path().to_path_buf(),
            )
        } else if path.is_dir() {
            let target = if subdir == "." {
                path.to_path_buf()
            } else {
                path.join(subdir)
            };
            (
                source.to_owned(),
                args.git_ref.clone().unwrap_or_else(|| "HEAD".to_owned()),
                "0000000000000000000000000000000000000000".to_owned(),
                target,
            )
        } else {
            let _ = validate_safe_remote_url(source)?;
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "pass --api-url <url> --account-id <id> to plan or deploy a remote HTTPS Git repository against a running ocd instance",
            ));
        }
    };

    build_plan_from_inspection(
        args,
        "offline",
        source_url,
        git_ref,
        commit_oid,
        &project_root,
    )
}

fn build_plan_from_inspection(
    args: &DeployCliArgs,
    instance_id: &str,
    source_url: String,
    git_ref: String,
    commit_oid: String,
    project_root: &Path,
) -> Result<DeployPlan, PlatformError> {
    let subdir = args.subdir.as_deref().unwrap_or(".");
    let inspection = inspect_project_static(project_root)?;
    let script_name = args
        .name
        .as_deref()
        .map(sanitize_worker_name)
        .or_else(|| inspection.script_name.clone())
        .or_else(|| args.template.clone())
        .unwrap_or_else(|| "worker".to_owned());
    let direct = is_direct_upload_eligible(&inspection);
    let build_mode = match args.build_mode {
        RequestedBuildMode::DirectUpload if !direct => {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "project requires a local build; pass --build-mode local_build to execute build commands locally",
            ));
        }
        RequestedBuildMode::LocalBuild => DeployBuildMode::LocalBuild,
        _ if direct => DeployBuildMode::DirectUpload,
        _ => DeployBuildMode::LocalBuild,
    };
    let cli_command = format_cli_command(
        &source_url,
        &git_ref,
        subdir,
        &script_name,
        args.template.as_deref(),
    );
    Ok(DeployPlan {
        schema_version: 1,
        instance_id: instance_id.to_owned(),
        source_url,
        git_ref,
        commit_oid,
        subdir: subdir.to_owned(),
        template_id: args.template.clone(),
        script_name,
        language: inspection.language.unwrap_or(DeployLanguage::Unknown),
        build_mode,
        broker_available: false,
        can_execute_on_server: direct && inspection.unresolved_fields.is_empty(),
        cli_command,
        bindings: inspection
            .bindings
            .iter()
            .map(|b| crate::deploy::PlannedBinding {
                name: b.binding_name.clone(),
                kind: b.kind.clone(),
                resource_name: b.resource_name.clone(),
                action: "create".to_owned(),
                existing_id: b.existing_id.clone(),
                resolved: b.resolved,
            })
            .collect(),
        secret_names: inspection.secret_names,
        unresolved_fields: inspection.unresolved_fields,
        d1_migrations: inspection
            .d1_migrations
            .iter()
            .map(|m| crate::deploy::PlannedD1Migration {
                database_name: m.database_name.clone(),
                binding_name: m.binding_name.clone(),
                migration_files: m.migration_files.clone(),
                has_existing_data: false,
                restore_point_warning: format!(
                    "{} D1 migration file(s) detected for '{}'",
                    m.migration_files.len(),
                    m.database_name
                ),
            })
            .collect(),
        required_capabilities: vec!["workers".to_owned()],
        capability_blockers: Vec::new(),
        warnings: inspection.warnings,
    })
}

fn emit_plan_or_require_yes(
    args: &DeployCliArgs,
    plan: &DeployPlan,
    stdout: &mut impl Write,
) -> Result<ExitCode, PlatformError> {
    if args.json {
        serde_json::to_writer(&mut *stdout, plan).map_err(|_| io_failed())?;
        writeln!(stdout).map_err(|_| io_failed())?;
    } else {
        write_plan_human(plan, stdout)?;
    }
    if !args.plan_only && !args.yes {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "re-run with --yes to confirm and execute this DeployPlan",
        ));
    }
    Ok(ExitCode::from(ExitClass::Ok.code()))
}

fn write_plan_human(plan: &DeployPlan, stdout: &mut impl Write) -> Result<(), PlatformError> {
    writeln!(
        stdout,
        "DEPLOY_PLAN script={} commit={} subdir={} mode={}",
        plan.script_name,
        plan.commit_oid,
        plan.subdir,
        plan.build_mode.as_str()
    )
    .map_err(|_| io_failed())?;
    for binding in &plan.bindings {
        writeln!(
            stdout,
            "  binding {} ({}) -> {} [{}]",
            binding.name, binding.kind, binding.resource_name, binding.action
        )
        .map_err(|_| io_failed())?;
    }
    if !plan.secret_names.is_empty() {
        writeln!(stdout, "  secrets: {}", plan.secret_names.join(", ")).map_err(|_| io_failed())?;
    }
    if !plan.unresolved_fields.is_empty() {
        writeln!(
            stdout,
            "  unresolved_fields: {}",
            plan.unresolved_fields.join(", ")
        )
        .map_err(|_| io_failed())?;
    }
    for blocker in &plan.capability_blockers {
        writeln!(stdout, "  BLOCKER {}: {}", blocker.code, blocker.message)
            .map_err(|_| io_failed())?;
    }
    Ok(())
}

fn default_templates_cache_root(scope: ServiceScope) -> Option<PathBuf> {
    InstanceRegistry::production()
        .ok()
        .map(|reg| reg.root_for(scope).to_path_buf())
}
