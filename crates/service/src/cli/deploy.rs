//! P29.1 (`ocd deploy`) and P29.5 (`ocd templates`) CLI handlers reusing the unified deploy pipeline.

use super::*;
use crate::deploy::{
    DeployPlan, DeployPlanRequest, RequestedBuildMode, format_cli_command,
    inspect::{
        DeployLanguage, inspect_project_static, is_direct_upload_eligible, sanitize_worker_name,
    },
};
use crate::templates::catalog::TemplateFilter;
use crate::templates::{get_template, list_templates, materialize_embedded_template, sync_catalog};
use open_compute_artifacts::{
    CheckoutLimits, checkout_pinned_subtree, resolve_commit_oid, validate_safe_remote_url,
};
use open_compute_core::{ErrorCode, PlatformError, SecretString};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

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

/// Execute `ocd deploy <source>` against either a running `ocd` API or offline local inspection.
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

    // If `--api-url` and `--account-id` are provided, drive the live `ocd` unified deploy API!
    if let (Some(api_url), Some(account_id)) = (args.api_url.as_deref(), args.account_id.as_deref())
    {
        return run_remote_deploy(&args, api_url, account_id, stdout).await;
    }

    // Otherwise run offline static read-only inspection & DeployPlan generation (never mutates!).
    let plan = build_offline_cli_plan(&args, scope)?;
    if args.json {
        serde_json::to_writer(&mut *stdout, &plan).map_err(|_| io_failed())?;
        writeln!(stdout).map_err(|_| io_failed())?;
    } else {
        write_plan_human(&plan, stdout)?;
    }

    if !args.plan_only && !args.yes {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "pass --plan for read-only inspection, or --api-url <url> --account-id <id> --yes to execute against a running ocd instance",
        ));
    }
    if !args.plan_only && args.api_url.is_none() {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "pass --api-url <url> and --account-id <id> to execute deployment against an ocd instance",
        ));
    }

    Ok(ExitCode::from(ExitClass::Ok.code()))
}

async fn run_remote_deploy(
    args: &DeployCliArgs,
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
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|_| PlatformError::new(ErrorCode::ResourceUnavailable, "HTTP client failed"))?;

    let plan_payload = DeployPlanRequest {
        source_url: args.source.clone(),
        git_ref: args.git_ref.clone(),
        subdir: args.subdir.clone(),
        script_name: args.name.clone(),
        template_id: args.template.clone(),
        build_mode: args.build_mode,
        ..DeployPlanRequest::default()
    };
    let plan_body = serde_json::to_vec(&plan_payload).map_err(|_| {
        PlatformError::new(
            ErrorCode::PlatformUnavailable,
            "failed to encode deploy plan request",
        )
    })?;
    let plan_resp = client
        .post(format!(
            "{base}/client/v4/accounts/{account_id}/open-compute/deploy/plan"
        ))
        .bearer_auth(&token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(plan_body)
        .send()
        .await
        .map_err(|_| {
            PlatformError::new(
                ErrorCode::ResourceUnavailable,
                "failed to reach ocd deploy plan endpoint",
            )
        })?;
    let plan_bytes = plan_resp.bytes().await.map_err(|_| {
        PlatformError::new(
            ErrorCode::PlatformUnavailable,
            "failed to read deploy plan response",
        )
    })?;
    let plan_json: serde_json::Value = serde_json::from_slice(&plan_bytes).map_err(|_| {
        PlatformError::new(
            ErrorCode::PlatformUnavailable,
            "invalid JSON from deploy plan endpoint",
        )
    })?;
    if !plan_json
        .get("success")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "deploy plan request was rejected by the server",
        ));
    }
    let plan: DeployPlan = serde_json::from_value(plan_json["result"].clone()).map_err(|_| {
        PlatformError::new(
            ErrorCode::PlatformUnavailable,
            "unexpected deploy plan schema",
        )
    })?;

    if args.plan_only || !args.yes {
        if args.json {
            serde_json::to_writer(&mut *stdout, &plan).map_err(|_| io_failed())?;
            writeln!(stdout).map_err(|_| io_failed())?;
        } else {
            write_plan_human(&plan, stdout)?;
        }
        if !args.plan_only && !args.yes {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "re-run with --yes to confirm and execute this DeployPlan",
            ));
        }
        return Ok(ExitCode::from(ExitClass::Ok.code()));
    }

    // Read secret values ONLY from named env vars — NEVER from CLI argv!
    let mut secrets: BTreeMap<String, String> = BTreeMap::new();
    for env_key in &args.secrets_env {
        let secret = SecretString::new(std::env::var(env_key).map_err(|_| {
            PlatformError::new(
                ErrorCode::SecretRefInvalid,
                "named secret environment variable is not set",
            )
        })?);
        secrets.insert(env_key.clone(), secret.expose().to_owned());
    }

    let exec_payload = serde_json::json!({
        "source_url": plan.source_url,
        "git_ref": plan.git_ref,
        "commit_oid": plan.commit_oid,
        "subdir": plan.subdir,
        "script_name": plan.script_name,
        "template_id": plan.template_id,
        "build_mode": plan.build_mode,
        "secrets": secrets,
        "acknowledge_d1_migrations": args.yes,
    });
    let exec_body = serde_json::to_vec(&exec_payload).map_err(|_| {
        PlatformError::new(
            ErrorCode::PlatformUnavailable,
            "failed to encode deploy execute request",
        )
    })?;
    let exec_resp = client
        .post(format!(
            "{base}/client/v4/accounts/{account_id}/open-compute/deploy/execute"
        ))
        .bearer_auth(&token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(exec_body)
        .send()
        .await
        .map_err(|_| {
            PlatformError::new(
                ErrorCode::ResourceUnavailable,
                "failed to reach ocd deploy execute endpoint",
            )
        })?;
    let exec_bytes = exec_resp.bytes().await.map_err(|_| {
        PlatformError::new(
            ErrorCode::PlatformUnavailable,
            "failed to read deploy execute response",
        )
    })?;
    let exec_json: serde_json::Value = serde_json::from_slice(&exec_bytes).map_err(|_| {
        PlatformError::new(
            ErrorCode::PlatformUnavailable,
            "invalid JSON from deploy execute endpoint",
        )
    })?;
    if !exec_json
        .get("success")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "deploy execution was rejected by the server",
        ));
    }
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
        materialize_embedded_template(&entry.id, tempdir.path())?;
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
            // Validate remote URL strictly (reject embedded credentials / non-HTTPS).
            let _ = validate_safe_remote_url(source)?;
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "pass --api-url <url> --account-id <id> to plan or deploy a remote HTTPS Git repository against a running ocd instance",
            ));
        }
    };

    let inspection = inspect_project_static(&project_root)?;
    let script_name = args
        .name
        .as_deref()
        .map(sanitize_worker_name)
        .or_else(|| inspection.script_name.clone())
        .or_else(|| args.template.clone())
        .unwrap_or_else(|| "worker".to_owned());
    let direct = is_direct_upload_eligible(&inspection);
    let build_mode = if direct {
        crate::deploy::DeployBuildMode::DirectUpload
    } else {
        crate::deploy::DeployBuildMode::LocalBuild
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
        instance_id: "offline".to_owned(),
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
