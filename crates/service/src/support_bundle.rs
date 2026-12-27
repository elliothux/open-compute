//! Allowlisted, secret-scanned local P1 support bundle generation.

use crate::capabilities::platform_release_metadata;
use crate::config_load::LoadedConfig;
use crate::doctor::{DoctorMode, doctor_report};
use crate::metrics::MetricsRegistry;
use base64::Engine as _;
use open_compute_artifacts::ObjectBackend;
use open_compute_core::{
    AiAuthConfig, BindingKind, ErrorCode, ObjectStorageConfig, PlatformError, PlatformStatus,
    ResourceAvailability,
};
use open_compute_document_parser::{PARSER_CONTRACT_SHA256, TESSDATA_CONTRACT_SHA256};
use open_compute_storage::ai_search::AI_SEARCH_SCHEMA_VERSION;
use open_compute_storage::data_dir::read_operation_receipt;
use open_compute_storage::inspect::{
    inspect_control_db, inspect_operator_event_count, inspect_resources,
};
use open_compute_storage::scheduler::inspect_scheduler_db_readonly as inspect_scheduler_db;
use open_compute_storage::vectorize::VECTORIZE_SCHEMA_VERSION;
#[cfg(unix)]
use rustix::fs::{Mode, OFlags};
use serde::Serialize;
use sha2::Digest as _;
use std::fs::File;
use std::io::{Read as _, Write as _};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path};

const MAX_RECEIPT_BYTES: u64 = 64 * 1024;

/// Secret-free support bundle completion result.
#[derive(Clone, Debug, Serialize)]
pub struct SupportBundleResult {
    /// Output schema version.
    pub schema_version: u32,
    /// Absolute output path.
    pub output: String,
    /// Final archive byte size.
    pub bytes: u64,
    /// SHA-256 of the complete archive.
    pub sha256: String,
    /// Number of allowlisted archive entries.
    pub entries: u32,
}

/// Generate a bounded local tar containing only explicit secret-free diagnostics.
pub async fn create_support_bundle(
    loaded: &LoadedConfig,
    output: &Path,
    server: &open_compute_core::DaemonServerConfig,
) -> Result<SupportBundleResult, PlatformError> {
    create_support_bundle_for_scope(
        loaded,
        output,
        server,
        crate::instance_registry::ServiceScope::User,
    )
    .await
}

/// Generate a bounded local tar for an explicit operator service scope.
pub(crate) async fn create_support_bundle_for_scope(
    loaded: &LoadedConfig,
    output: &Path,
    server: &open_compute_core::DaemonServerConfig,
    scope: crate::instance_registry::ServiceScope,
) -> Result<SupportBundleResult, PlatformError> {
    validate_output(output)?;
    let release = platform_release_metadata(loaded)?;
    let mut doctor = doctor_report(loaded, DoctorMode::Basic, scope, None).await;
    for check in &mut doctor.checks {
        if check.name == "resource_catalog"
            && let Some(value) = check.value.as_deref()
        {
            check.value = Some(format!("sha256:{}", hash_identifier(value)));
        }
    }
    let metrics = MetricsRegistry::new(
        &loaded.config.metrics,
        env!("CARGO_PKG_VERSION"),
        &release.release.workerd_version,
    )?
    .render(&PlatformStatus::starting());
    let (compatibility, system_workers) = open_compute_runtime::embedded_runtime_compatibility()?;
    let mut entries = vec![
        json_entry("release.json", &release)?,
        json_entry("config-policy.json", &redacted_policy(loaded))?,
        json_entry("object-storage.json", &object_storage_summary(loaded))?,
        json_entry("doctor.json", &doctor)?,
        ("metrics.prom".to_owned(), metrics.into_bytes()),
        json_entry("schema.json", &schema_summary(loaded))?,
        json_entry("files.json", &file_summary(loaded))?,
        json_entry("operator-events.json", &operator_event_summary(loaded))?,
        json_entry("search.json", &search_summary(loaded)?)?,
        json_entry(
            "deployment-runtime.json",
            &deployment_runtime_summary(loaded)?,
        )?,
        json_entry(
            "workerd-compatibility.json",
            &serde_json::json!({
                "compatibility": compatibility,
                "system_workers": system_workers,
            }),
        )?,
    ];
    if let Some(bytes) = workerd_last_exit(loaded)? {
        entries.push(("workerd-last-exit.json".to_owned(), bytes));
    }
    entries.extend(receipt_entries(loaded)?);
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let max_bytes = usize::try_from(loaded.config.hardening.max_support_bundle_bytes)
        .map_err(|_| bundle_invalid())?;
    let archive = build_tar_archive(&entries, max_bytes)?;
    let needles = secret_needles(loaded, server, scope)?;
    scan_secrets(&archive, &needles)?;
    let mut file = create_bundle_output_nofollow(output)?;
    let write_result = file.write_all(&archive).and_then(|()| file.sync_all());
    drop(file);
    if write_result.is_err() {
        let _ = std::fs::remove_file(output);
        return Err(bundle_invalid());
    }
    let mut persisted = Vec::with_capacity(archive.len());
    File::open(output)
        .and_then(|mut file| file.read_to_end(&mut persisted))
        .map_err(|_| bundle_invalid())?;
    if persisted != archive {
        let _ = std::fs::remove_file(output);
        return Err(bundle_invalid());
    }
    scan_secrets(&persisted, &needles)?;
    let digest = sha2::Sha256::digest(&persisted);
    Ok(SupportBundleResult {
        schema_version: 1,
        output: output.to_string_lossy().into_owned(),
        bytes: archive.len() as u64,
        sha256: hex::encode(digest),
        entries: u32::try_from(entries.len()).map_err(|_| bundle_invalid())?,
    })
}

fn workerd_last_exit(loaded: &LoadedConfig) -> Result<Option<Vec<u8>>, PlatformError> {
    let path = crate::runtime_diagnostics::path(&loaded.config.data.path);
    if !path.exists() {
        return Ok(None);
    }
    open_compute_storage::fs::validate_owned_file(&path).map_err(|_| bundle_invalid())?;
    let bytes = std::fs::read(path).map_err(|_| bundle_invalid())?;
    if bytes.len() > 40 * 1024 || serde_json::from_slice::<serde_json::Value>(&bytes).is_err() {
        return Err(bundle_invalid());
    }
    Ok(Some(bytes))
}

fn deployment_runtime_summary(loaded: &LoadedConfig) -> Result<serde_json::Value, PlatformError> {
    let database = open_compute_storage::control_db::ControlDb::open(
        &loaded.config.data.path.join("control.sqlite"),
        loaded.config.data.sqlite_busy_timeout_ms,
    )
    .map_err(|_| bundle_invalid())?;
    let summary = open_compute_storage::worker_repository::WorkerRepository::new(&database)
        .deployment_runtime_assessments()
        .map_err(|_| bundle_invalid())?;
    serde_json::to_value(summary).map_err(|_| bundle_invalid())
}

fn redacted_policy(loaded: &LoadedConfig) -> serde_json::Value {
    let config = &loaded.config;
    let object_storage = match &config.object_storage {
        ObjectStorageConfig::Local(local) => serde_json::json!({
            "backend": "local",
            "format_version": 1,
            "system_prefix": local.prefix,
            "r2_prefix": local.r2_prefix,
            "free_space_hard_bytes": local.free_space_hard_bytes,
        }),
        ObjectStorageConfig::S3(s3) => serde_json::json!({
            "backend": "s3",
            "endpoint": s3.endpoint,
            "region": s3.region,
            "bucket": s3.bucket,
            "system_prefix": s3.prefix,
            "r2_prefix": s3.r2_prefix,
            "credential_source_configured": true,
        }),
    };
    serde_json::json!({
        "schema_version": 1,
        "auth": {
            "admin_auth_configured": true,
        },
        "data": {
            "path": config.data.path,
            "sqlite_busy_timeout_ms": config.data.sqlite_busy_timeout_ms,
            "free_space_soft_bytes": config.data.free_space_soft_bytes,
            "free_space_hard_bytes": config.data.free_space_hard_bytes,
            "master_key_source": if config.data.master_key_env.is_some() { "env_or_file" } else { "file" },
        },
        "object_storage": object_storage,
        "limits": {
            "hardening": config.hardening,
            "workers": config.workers,
            "kv": config.kv,
            "r2": config.r2,
            "d1": config.d1,
            "durable_objects": config.durable_objects,
            "scheduler": config.scheduler,
        }
    })
}

fn object_storage_summary(loaded: &LoadedConfig) -> serde_json::Value {
    let stored = inspect_control_db(
        &loaded.config.data.path.join("control.sqlite"),
        loaded.config.data.sqlite_busy_timeout_ms,
    )
    .ok()
    .map(|(_, identity)| identity);
    let stored_kind = stored
        .as_ref()
        .and_then(|identity| identity.object_backend_kind)
        .map(open_compute_core::ObjectStorageKind::as_str);
    let stored_fingerprint = stored
        .as_ref()
        .and_then(|identity| identity.object_authority_sha256)
        .map(hex::encode);
    match &loaded.config.object_storage {
        ObjectStorageConfig::Local(local) => {
            let inspected = ObjectBackend::inspect_local_authority(local).ok();
            serde_json::json!({
                "schema_version": 1,
                "backend": "local",
                "format_version": 1,
                "stored_backend": stored_kind,
                "stored_authority_fingerprint": stored_fingerprint,
                "authority_fingerprint": inspected.as_ref().map(|(_, fingerprint, _)| hex::encode(fingerprint)),
                "available_bytes": inspected.as_ref().map(|(_, _, available)| *available),
                "free_space_soft_bytes": local.free_space_soft_bytes,
                "free_space_hard_bytes": local.free_space_hard_bytes,
            })
        }
        ObjectStorageConfig::S3(_) => serde_json::json!({
            "schema_version": 1,
            "backend": "s3",
            "format_version": serde_json::Value::Null,
            "stored_backend": stored_kind,
            "stored_authority_fingerprint": stored_fingerprint,
            "available_bytes": serde_json::Value::Null,
        }),
    }
}

fn schema_summary(loaded: &LoadedConfig) -> serde_json::Value {
    let control = inspect_control_db(
        &loaded.config.data.path.join("control.sqlite"),
        loaded.config.data.sqlite_busy_timeout_ms,
    )
    .ok()
    .map(|(version, identity)| {
        serde_json::json!({
            "version": version,
            "instance_id_hash": hash_identifier(&identity.instance_id.to_string()),
        })
    });
    let scheduler = inspect_scheduler_db(
        &loaded.config.data.path.join("control.sqlite"),
        loaded.config.data.sqlite_busy_timeout_ms,
        open_compute_core::wall_time_ms(),
    )
    .ok()
    .map(|value| {
        serde_json::json!({
            "version": value.schema_version,
            "invalid_rows": value.invalid_rows,
            "summary": value.summary,
        })
    });
    serde_json::json!({
        "schema_version": 1,
        "control": control,
        "scheduler": scheduler,
    })
}

fn file_summary(loaded: &LoadedConfig) -> serde_json::Value {
    let root = &loaded.config.data.path;
    let mut values = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten().take(128) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if matches!(
                name.as_str(),
                "keys" | "do" | "kv" | "d1" | "vectorize" | "ai-search"
            ) {
                values.push(serde_json::json!({"name": name, "type": "redacted_tree"}));
                continue;
            }
            if let Ok(metadata) = std::fs::symlink_metadata(entry.path()) {
                #[cfg(unix)]
                let mode = serde_json::json!(metadata.permissions().mode() & 0o777);
                #[cfg(windows)]
                let mode = serde_json::Value::Null;
                values.push(serde_json::json!({
                    "name": name,
                    "type": if open_compute_host::is_reparse_point(&metadata) { "symlink" } else if metadata.is_dir() { "directory" } else if metadata.is_file() { "file" } else { "other" },
                    "mode": mode,
                    "size": if metadata.is_file() { Some(metadata.len()) } else { None },
                }));
            }
        }
    }
    serde_json::json!({"schema_version": 1, "entries": values})
}

fn operator_event_summary(loaded: &LoadedConfig) -> serde_json::Value {
    let path = loaded.config.data.path.join("control.sqlite");
    let counts =
        inspect_operator_event_count(&path, loaded.config.data.sqlite_busy_timeout_ms).ok();
    serde_json::json!({"schema_version": 1, "bounded_total": counts})
}

pub(crate) fn search_summary(loaded: &LoadedConfig) -> Result<serde_json::Value, PlatformError> {
    let path = loaded.config.data.path.join("control.sqlite");
    let resources = inspect_resources(&path, loaded.config.data.sqlite_busy_timeout_ms, 10_000)?;
    let counts = |kind| {
        let selected = resources.iter().filter(|resource| resource.kind == kind);
        let total = selected.clone().count();
        let healthy = selected
            .clone()
            .filter(|resource| resource.availability == ResourceAvailability::Healthy)
            .count();
        let degraded = selected
            .clone()
            .filter(|resource| resource.availability == ResourceAvailability::Degraded)
            .count();
        let unavailable = selected
            .filter(|resource| resource.availability == ResourceAvailability::Unavailable)
            .count();
        serde_json::json!({
            "total": total,
            "healthy": healthy,
            "degraded": degraded,
            "unavailable": unavailable,
        })
    };
    Ok(serde_json::json!({
        "schema_version": 3,
        "resource_count_bound": 10_000,
        "resources": {
            "vectorize_index": counts(BindingKind::VectorizeIndex),
            "ai_search_namespace": counts(BindingKind::AiSearchNamespace),
            "ai_search_instance": counts(BindingKind::AiSearchInstance),
        },
        "contracts": {
            "vectorize_schema_version": VECTORIZE_SCHEMA_VERSION,
            "ai_search_schema_version": AI_SEARCH_SCHEMA_VERSION,
            "ai_backend_catalog_sha256": ai_backend_catalog_sha256(loaded)?,
            "document_parser_contract_sha256": PARSER_CONTRACT_SHA256,
            "tessdata_contract_sha256": TESSDATA_CONTRACT_SHA256,
        }
    }))
}

fn ai_backend_catalog_sha256(loaded: &LoadedConfig) -> Result<String, PlatformError> {
    let config = &loaded.config.ai;
    config.validate()?;
    let mut digest = sha2::Sha256::new();
    digest.update(b"open-compute/ai-backend-catalog/v4\0");
    for value in [
        u64::from(config.max_provider_in_flight),
        u64::from(config.max_embedding_inputs_per_batch),
        config.max_provider_request_bytes,
        config.max_provider_response_bytes,
        u64::from(config.max_vlm_in_flight),
        u64::from(config.max_vlm_images_per_document),
        config.max_vlm_request_bytes,
        config.max_vlm_response_bytes,
        config.provider_timeout_ms,
        config.query_timeout_ms,
    ] {
        digest_part(&mut digest, &value.to_be_bytes());
    }
    digest_part(
        &mut digest,
        config
            .default_embedding_model
            .as_deref()
            .unwrap_or("")
            .as_bytes(),
    );
    digest_part(
        &mut digest,
        config
            .default_generation_model
            .as_deref()
            .unwrap_or("")
            .as_bytes(),
    );
    digest_part(
        &mut digest,
        config
            .default_reranking_model
            .as_deref()
            .unwrap_or("")
            .as_bytes(),
    );
    digest_part(
        &mut digest,
        config.default_vlm_model.as_deref().unwrap_or("").as_bytes(),
    );
    for (name, backend) in &config.backends {
        digest_part(&mut digest, name.as_bytes());
        digest_part(&mut digest, backend.protocol.as_str().as_bytes());
        digest_part(&mut digest, backend.endpoint.as_bytes());
        digest_part(&mut digest, backend.auth.kind_token().as_bytes());
        digest_part(
            &mut digest,
            backend
                .auth
                .header_name()
                .as_deref()
                .unwrap_or("")
                .as_bytes(),
        );
        let mut headers = backend
            .headers
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value))
            .collect::<Vec<_>>();
        headers.sort_by(|left, right| left.0.cmp(&right.0));
        let headers = serde_json::to_vec(&headers).map_err(|_| bundle_invalid())?;
        digest_part(&mut digest, &headers);
    }
    for alias in config.embedding_models.keys() {
        let contract = config.resolve_embedding_model(Some(alias))?;
        digest_part(&mut digest, contract.contract_sha256.as_bytes());
    }
    for (alias, model) in &config.generation_models {
        digest_part(&mut digest, alias.as_bytes());
        let bytes = serde_json::to_vec(model).map_err(|_| bundle_invalid())?;
        digest_part(&mut digest, &bytes);
    }
    for (alias, model) in &config.reranking_models {
        digest_part(&mut digest, alias.as_bytes());
        let bytes = serde_json::to_vec(model).map_err(|_| bundle_invalid())?;
        digest_part(&mut digest, &bytes);
    }
    for alias in config.vlm_models.keys() {
        digest_part(&mut digest, alias.as_bytes());
        if config.default_vlm_model.as_deref() == Some(alias.as_str()) {
            let contract = config
                .resolve_default_vlm_model()?
                .ok_or_else(bundle_invalid)?;
            digest_part(&mut digest, contract.contract_sha256.as_bytes());
        } else {
            let bytes =
                serde_json::to_vec(&config.vlm_models[alias]).map_err(|_| bundle_invalid())?;
            digest_part(&mut digest, &bytes);
        }
    }
    Ok(hex::encode(digest.finalize()))
}

fn digest_part(digest: &mut sha2::Sha256, value: &[u8]) {
    digest.update(u64::try_from(value.len()).unwrap_or(u64::MAX).to_be_bytes());
    digest.update(value);
}

fn receipt_entries(loaded: &LoadedConfig) -> Result<Vec<(String, Vec<u8>)>, PlatformError> {
    let mut values = Vec::new();
    for name in ["last-snapshot.json", "last-restore.json"] {
        let path = loaded.config.data.path.join("operations").join(name);
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if open_compute_host::is_reparse_point(&metadata)
            || !metadata.file_type().is_file()
            || metadata.len() > MAX_RECEIPT_BYTES
        {
            continue;
        }
        let bytes = read_operation_receipt(&loaded.config.data.path, name, MAX_RECEIPT_BYTES)
            .map_err(|_| bundle_invalid())?;
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| bundle_invalid())?;
        values.push((
            format!("receipts/{name}"),
            serde_json::to_vec(&value).map_err(|_| bundle_invalid())?,
        ));
    }
    Ok(values)
}

fn secret_needles(
    loaded: &LoadedConfig,
    server: &open_compute_core::DaemonServerConfig,
    scope: crate::instance_registry::ServiceScope,
) -> Result<Vec<zeroize::Zeroizing<Vec<u8>>>, PlatformError> {
    use zeroize::Zeroizing;
    let key =
        open_compute_storage::master_key::inspect_existing_with_env(&loaded.config.data, |name| {
            loaded.env.get_or_process(name)
        })?;
    let mut values = vec![
        Zeroizing::new(key.bytes().expose().to_vec()),
        Zeroizing::new(
            base64::engine::general_purpose::STANDARD
                .encode(key.bytes().expose())
                .into_bytes(),
        ),
    ];
    for (_, secret) in loaded.env.iter() {
        values.push(Zeroizing::new(secret.expose().as_bytes().to_vec()));
    }
    if let ObjectStorageConfig::S3(s3) = &loaded.config.object_storage {
        let credentials = open_compute_artifacts::resolve_s3_credentials_with(s3, &loaded.env)?;
        values.push(Zeroizing::new(
            credentials.access_key_id().expose().as_bytes().to_vec(),
        ));
        values.push(Zeroizing::new(
            credentials.secret_access_key().expose().as_bytes().to_vec(),
        ));
    }
    values.push(Zeroizing::new(
        crate::auth::resolve_admin_auth_for_scope_with_env(&server.admin_auth, scope, &loaded.env)?
            .expose()
            .as_bytes()
            .to_vec(),
    ));
    for backend in loaded.config.ai.backends.values() {
        match &backend.auth {
            AiAuthConfig::Bearer { secret } | AiAuthConfig::Header { secret, .. } => {
                values.push(Zeroizing::new(
                    crate::auth::resolve_admin_auth_for_scope_with_env(secret, scope, &loaded.env)?
                        .expose()
                        .as_bytes()
                        .to_vec(),
                ));
            }
            AiAuthConfig::None => {}
        }
    }
    for provider in loaded.config.ai.source_providers.values() {
        values.push(Zeroizing::new(
            crate::auth::resolve_admin_auth_for_scope_with_env(
                &provider.credential,
                scope,
                &loaded.env,
            )?
            .expose()
            .as_bytes()
            .to_vec(),
        ));
    }
    values.retain(|value| value.len() >= 4);
    Ok(values)
}

fn scan_secrets(
    bytes: &[u8],
    needles: &[zeroize::Zeroizing<Vec<u8>>],
) -> Result<(), PlatformError> {
    if needles.iter().any(|needle| {
        bytes
            .windows(needle.len())
            .any(|window| window == needle.as_slice())
    }) {
        return Err(PlatformError::new(
            ErrorCode::SupportBundleInvalid,
            "support bundle secret canary matched",
        ));
    }
    Ok(())
}

fn json_entry(name: &str, value: &impl Serialize) -> Result<(String, Vec<u8>), PlatformError> {
    Ok((
        name.to_owned(),
        serde_json::to_vec(value).map_err(|_| bundle_invalid())?,
    ))
}

struct BoundedTarBuffer {
    bytes: Vec<u8>,
    max_bytes: usize,
    exceeded: bool,
}

impl std::io::Write for BoundedTarBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len().saturating_add(buf.len()) > self.max_bytes {
            self.exceeded = true;
            return Err(std::io::Error::other(
                "support bundle exceeds the configured limit",
            ));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn build_tar_archive(
    entries: &[(String, Vec<u8>)],
    max_bytes: usize,
) -> Result<Vec<u8>, PlatformError> {
    let mut builder = tar::Builder::new(BoundedTarBuffer {
        bytes: Vec::new(),
        max_bytes,
        exceeded: false,
    });
    for (name, contents) in entries {
        if name.is_empty() || name.len() > 100 || name.starts_with('/') || name.contains("..") {
            return Err(bundle_invalid());
        }
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(0o600);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_size(contents.len() as u64);
        if builder
            .append_data(&mut header, name, contents.as_slice())
            .is_err()
        {
            return Err(if builder.get_ref().exceeded {
                bundle_limit_exceeded()
            } else {
                bundle_invalid()
            });
        }
    }
    let buffer = builder.into_inner().map_err(|_| bundle_limit_exceeded())?;
    Ok(buffer.bytes)
}

fn bundle_limit_exceeded() -> PlatformError {
    PlatformError::new(
        ErrorCode::SupportBundleInvalid,
        "support bundle exceeds the configured limit",
    )
}

fn validate_output(output: &Path) -> Result<(), PlatformError> {
    if !output.is_absolute()
        || output
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        || output.exists()
        || std::fs::symlink_metadata(output).is_ok()
    {
        return Err(bundle_invalid());
    }
    let parent = output.parent().ok_or_else(bundle_invalid)?;
    if crate::config_load::canonicalize_path(parent).map_err(|_| bundle_invalid())? != parent {
        return Err(bundle_invalid());
    }
    Ok(())
}

fn create_bundle_output_nofollow(output: &Path) -> Result<File, PlatformError> {
    #[cfg(unix)]
    {
        let fd = rustix::fs::open(
            output,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|_| bundle_invalid())?;
        Ok(File::from(fd))
    }
    #[cfg(windows)]
    {
        open_compute_host::open_regular_nofollow(output, false, true, true)
            .map_err(|_| bundle_invalid())
    }
}

fn hash_identifier(value: &str) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(value.as_bytes()))
}

fn bundle_invalid() -> PlatformError {
    PlatformError::new(
        ErrorCode::SupportBundleInvalid,
        "support bundle operation failed validation",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tar_archive_is_deterministic_ustar_and_enforces_bounds_and_paths() {
        let entries = vec![
            (
                "receipts/last-snapshot.json".to_owned(),
                b"{\"ok\":true}".to_vec(),
            ),
            ("release.json".to_owned(), b"{\"v\":1}".to_vec()),
        ];
        let first = build_tar_archive(&entries, 16 * 1024).unwrap();
        let second = build_tar_archive(&entries, 16 * 1024).unwrap();
        assert_eq!(first, second, "support bundle tar must be deterministic");
        assert_eq!(first.len() % 512, 0);

        let mut reader = tar::Archive::new(first.as_slice());
        let mut unpacked = Vec::new();
        for item in reader.entries().unwrap() {
            let mut entry = item.unwrap();
            let header = entry.header();
            assert_eq!(header.entry_type(), tar::EntryType::Regular);
            assert_eq!(header.mode().unwrap(), 0o600);
            assert_eq!(header.uid().unwrap(), 0);
            assert_eq!(header.gid().unwrap(), 0);
            assert_eq!(header.mtime().unwrap(), 0);
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            let mut body = Vec::new();
            entry.read_to_end(&mut body).unwrap();
            unpacked.push((path, body));
        }
        assert_eq!(unpacked, entries);

        assert_eq!(
            build_tar_archive(&entries, first.len() - 1)
                .unwrap_err()
                .code(),
            ErrorCode::SupportBundleInvalid
        );
        for bad_name in ["", "/abs.json", "../escape.json", &"a".repeat(101)] {
            assert_eq!(
                build_tar_archive(&[(bad_name.to_owned(), b"{}".to_vec())], 16 * 1024)
                    .unwrap_err()
                    .code(),
                ErrorCode::SupportBundleInvalid,
                "bad path must fail closed: {bad_name}"
            );
        }
    }
}
