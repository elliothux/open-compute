//! Bounded streaming parser for Cloudflare Worker multipart uploads.

use super::model::WorkerUploadMetadata;
use axum::extract::Multipart;
use open_compute_core::{ErrorCode, PlatformError};
#[cfg(test)]
use open_compute_workers::ModuleInput;
use open_compute_workers::bundle::StagedModuleInput;
use open_compute_workers::{
    BundleLimits, CanonicalBundle, ModuleType, StagedBundle, VersionBundle,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const METADATA_PART: &str = "metadata";
pub(super) const MAX_METADATA_BYTES: usize = 1024 * 1024;
pub(super) const MAX_METADATA_BINDINGS: usize = 256;
pub(super) const MAX_SDK_METADATA_FIELDS: usize = 2_048;
pub(super) const MAX_SDK_FIELD_NAME_BYTES: usize = 4 * 1024;
pub(super) const MAX_BOUNDARY_BYTES: usize = 70;
const MAX_MODULE_PART_NAME_BYTES: usize = 1_024;
const MAX_PART_FIXED_WIRE_BYTES: usize = 512;
const MAX_UPLOAD_PARTS: usize = MAX_SDK_METADATA_FIELDS + BundleLimits::DEFAULT.max_modules;
const MAX_MULTIPART_WIRE_OVERHEAD: usize = MAX_SDK_METADATA_FIELDS * MAX_SDK_FIELD_NAME_BYTES
    + BundleLimits::DEFAULT.max_modules * MAX_MODULE_PART_NAME_BYTES * 2
    + MAX_UPLOAD_PARTS * (MAX_PART_FIXED_WIRE_BYTES + MAX_BOUNDARY_BYTES)
    + MAX_BOUNDARY_BYTES;

/// Maximum complete Worker upload wire body accepted by the fixed P6 surface.
pub(crate) const MAX_BODY_BYTES: usize =
    BundleLimits::DEFAULT.max_total_module_bytes + MAX_METADATA_BYTES + MAX_MULTIPART_WIRE_OVERHEAD;

/// Maximum concurrent streaming Worker uploads admitted before upload serialization.
pub(crate) const DEFAULT_MAX_CONCURRENT_UPLOADS: usize = 4;
/// Maximum cumulative bytes staged across concurrent Worker uploads before rejecting with 429.
pub(crate) const DEFAULT_MAX_STAGED_UPLOAD_BYTES: usize = 256 * 1024 * 1024;
pub(crate) const UPLOAD_STREAM_TIMEOUT: Duration = Duration::from_secs(120);

/// Pre-allocation concurrency and byte budget for streaming Worker multipart uploads.
///
/// Stops concurrent uploaders from exhausting host memory or staging disk before
/// upload serialization runs. Leases release concurrency and reserved bytes on drop.
#[derive(Debug)]
pub(crate) struct UploadAdmission {
    concurrency: Arc<tokio::sync::Semaphore>,
    max_staged_bytes: usize,
    in_flight_bytes: Arc<AtomicUsize>,
}

impl Default for UploadAdmission {
    fn default() -> Self {
        Self::new(
            DEFAULT_MAX_CONCURRENT_UPLOADS,
            DEFAULT_MAX_STAGED_UPLOAD_BYTES,
        )
    }
}

impl UploadAdmission {
    pub(crate) fn new(max_concurrent_uploads: usize, max_staged_bytes: usize) -> Self {
        Self {
            concurrency: Arc::new(tokio::sync::Semaphore::new(max_concurrent_uploads.max(1))),
            max_staged_bytes: max_staged_bytes.max(1),
            in_flight_bytes: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub(crate) fn try_acquire(&self) -> Result<UploadLease, PlatformError> {
        let permit = self
            .concurrency
            .clone()
            .try_acquire_owned()
            .map_err(|_| admission_busy("Worker upload concurrency limit reached"))?;
        Ok(UploadLease {
            _permit: permit,
            in_flight_bytes: self.in_flight_bytes.clone(),
            max_staged_bytes: self.max_staged_bytes,
            reserved_bytes: 0,
        })
    }

    #[cfg(test)]
    pub(crate) fn in_flight_bytes(&self) -> usize {
        self.in_flight_bytes.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn available_concurrency(&self) -> usize {
        self.concurrency.available_permits()
    }
}

/// RAII concurrency + byte reservation released automatically on completion, abort, or error.
#[derive(Debug)]
pub(crate) struct UploadLease {
    _permit: tokio::sync::OwnedSemaphorePermit,
    in_flight_bytes: Arc<AtomicUsize>,
    max_staged_bytes: usize,
    reserved_bytes: usize,
}

impl UploadLease {
    fn reserve(&mut self, additional: usize) -> Result<(), PlatformError> {
        if additional == 0 {
            return Ok(());
        }
        let mut current = self.in_flight_bytes.load(Ordering::Acquire);
        loop {
            let next = current
                .checked_add(additional)
                .filter(|total| *total <= self.max_staged_bytes)
                .ok_or_else(|| admission_busy("Worker upload staging byte budget exceeded"))?;
            match self.in_flight_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    self.reserved_bytes = self.reserved_bytes.saturating_add(additional);
                    return Ok(());
                }
                Err(observed) => current = observed,
            }
        }
    }

    fn shrink_to(&mut self, retained: usize) {
        if retained < self.reserved_bytes {
            let released = self.reserved_bytes - retained;
            self.in_flight_bytes.fetch_sub(released, Ordering::AcqRel);
            self.reserved_bytes = retained;
        }
    }
}

impl Drop for UploadLease {
    fn drop(&mut self) {
        if self.reserved_bytes != 0 {
            self.in_flight_bytes
                .fetch_sub(self.reserved_bytes, Ordering::AcqRel);
            self.reserved_bytes = 0;
        }
    }
}

/// Verified Worker bundle handed to the domain adapter either in memory or staged on disk.
#[derive(Clone, Debug)]
pub(crate) enum UploadedBundle {
    Canonical(CanonicalBundle),
    Staged(StagedBundle),
}

impl UploadedBundle {
    pub(crate) const fn sha256(&self) -> [u8; 32] {
        match self {
            Self::Canonical(bundle) => bundle.sha256(),
            Self::Staged(bundle) => bundle.sha256(),
        }
    }

    pub(crate) fn into_version_bundle(self) -> VersionBundle {
        match self {
            Self::Canonical(bundle) => VersionBundle::Canonical(bundle),
            Self::Staged(bundle) => VersionBundle::Staged(bundle),
        }
    }
}

/// Fully validated upload ready for the domain adapter, optionally holding a staged upload lease.
#[derive(Debug)]
pub(crate) struct ReadyWorkerUpload {
    pub metadata: WorkerUploadMetadata,
    pub bundle: Option<UploadedBundle>,
    _lease: Option<UploadLease>,
}

impl ReadyWorkerUpload {
    pub(crate) fn from_canonical(
        metadata: WorkerUploadMetadata,
        bundle: Option<UploadedBundle>,
    ) -> Self {
        Self {
            metadata,
            bundle,
            _lease: None,
        }
    }
}

impl From<ParsedWorkerUpload> for ReadyWorkerUpload {
    fn from(upload: ParsedWorkerUpload) -> Self {
        Self {
            metadata: upload.metadata,
            bundle: upload.bundle.map(UploadedBundle::Canonical),
            _lease: None,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct RawPart {
    pub(super) name: String,
    pub(super) file_name: Option<String>,
    pub(super) content_type: Option<String>,
    pub(super) bytes: Vec<u8>,
}

struct StagedPart {
    name: String,
    content_type: Option<String>,
    offset: u64,
    size: u64,
    sha256: String,
}

/// Fully validated upload ready for the immutable Version pipeline.
#[derive(Clone, Debug)]
pub(crate) struct ParsedWorkerUpload {
    /// Closed metadata emitted by the Cloudflare multipart generator.
    pub metadata: WorkerUploadMetadata,
    /// Canonical Worker bundle, absent only for an assets-only Version.
    pub bundle: Option<CanonicalBundle>,
}

/// Stream a Worker multipart request to disk under pre-allocation concurrency and byte bounds.
#[cfg(test)]
pub(crate) async fn parse_worker_upload_staged(
    multipart: Multipart,
    limits: BundleLimits,
    staging_dir: &Path,
    admission: &UploadAdmission,
) -> Result<ReadyWorkerUpload, PlatformError> {
    let lease = admission.try_acquire()?;
    tokio::time::timeout(
        UPLOAD_STREAM_TIMEOUT,
        parse_worker_upload_staged_with_lease(multipart, limits, staging_dir, lease),
    )
    .await
    .map_err(|_| {
        PlatformError::new(
            ErrorCode::BundleInvalid,
            "Worker multipart upload timed out",
        )
    })?
}

/// Stream a Worker multipart request using an already-acquired upload lease and caller deadline.
pub(crate) async fn parse_worker_upload_staged_with_lease(
    multipart: Multipart,
    limits: BundleLimits,
    staging_dir: &Path,
    lease: UploadLease,
) -> Result<ReadyWorkerUpload, PlatformError> {
    parse_worker_upload_staged_inner(multipart, limits, staging_dir, lease).await
}

async fn parse_worker_upload_staged_inner(
    mut multipart: Multipart,
    limits: BundleLimits,
    staging_dir: &Path,
    mut lease: UploadLease,
) -> Result<ReadyWorkerUpload, PlatformError> {
    std::fs::create_dir_all(staging_dir).map_err(map_staging_io_error)?;
    let parts_dir = tempfile::Builder::new()
        .prefix("oc-parts-")
        .tempdir_in(staging_dir)
        .map_err(map_staging_io_error)?;
    // Hold a single staging blob file for all module parts so 4,096-module uploads
    // (e.g. Python/Django bundles) use O(1) file descriptors instead of hitting EMFILE.
    let parts_blob = tempfile::tempfile_in(parts_dir.path()).map_err(map_staging_io_error)?;
    let mut parts_writer = BufWriter::with_capacity(64 * 1024, parts_blob);
    let mut blob_offset = 0_u64;
    let mut module_total = 0_usize;
    let mut metadata_total = 0_usize;
    let mut module_count = 0_usize;
    let mut metadata_field_count = 0_usize;
    let mut metadata_parts = Vec::new();
    let mut staged_parts = Vec::new();

    while let Some(mut field) = multipart.next_field().await.map_err(|_| invalid())? {
        let name = field.name().ok_or_else(invalid)?.to_owned();
        let is_metadata = name == METADATA_PART || name.starts_with("metadata[");
        if is_metadata {
            metadata_field_count = metadata_field_count.checked_add(1).ok_or_else(too_large)?;
            if metadata_field_count > MAX_SDK_METADATA_FIELDS {
                return Err(too_large());
            }
            super::sdk_multipart::validate_metadata_field_name(&name)?;
        } else {
            module_count = module_count.checked_add(1).ok_or_else(too_large)?;
            if module_count > limits.max_modules {
                return Err(too_large());
            }
            validate_part_name(&name)?;
        }
        let mut file_name = field.file_name().map(ToOwned::to_owned);
        if file_name.as_ref().is_some_and(|value| {
            value.len() > MAX_MODULE_PART_NAME_BYTES || value.chars().any(char::is_control)
        }) {
            return Err(invalid());
        }
        validate_part_headers(field.headers(), is_metadata)?;
        let content_type = field.content_type().map(ToOwned::to_owned);

        if is_metadata {
            let mut bytes = Vec::new();
            while let Some(chunk) = field.chunk().await.map_err(|_| invalid())? {
                metadata_total = metadata_total
                    .checked_add(chunk.len())
                    .ok_or_else(too_large)?;
                if metadata_total > MAX_METADATA_BYTES {
                    return Err(too_large());
                }
                lease.reserve(chunk.len())?;
                bytes.extend_from_slice(&chunk);
            }
            metadata_parts.push(RawPart {
                name,
                file_name,
                content_type,
                bytes,
            });
        } else {
            let part_name = if name == "files[]" {
                let resolved = file_name.take().ok_or_else(invalid)?;
                validate_part_name(&resolved)?;
                resolved
            } else {
                name
            };
            let part_offset = blob_offset;
            let mut hasher = Sha256::new();
            let mut part_size = 0_u64;
            while let Some(chunk) = field.chunk().await.map_err(|_| invalid())? {
                module_total = module_total
                    .checked_add(chunk.len())
                    .ok_or_else(too_large)?;
                // A part never exceeds its aggregate, so one module may use the whole module budget.
                if module_total > limits.max_total_module_bytes {
                    return Err(too_large());
                }
                lease.reserve(chunk.len())?;
                parts_writer
                    .write_all(&chunk)
                    .map_err(map_staging_io_error)?;
                hasher.update(&chunk);
                let chunk_u64 = u64::try_from(chunk.len()).map_err(|_| too_large())?;
                part_size = part_size.checked_add(chunk_u64).ok_or_else(too_large)?;
                blob_offset = blob_offset.checked_add(chunk_u64).ok_or_else(too_large)?;
            }
            staged_parts.push(StagedPart {
                name: part_name,
                content_type,
                offset: part_offset,
                size: part_size,
                sha256: hex::encode(hasher.finalize()),
            });
        }
    }
    parts_writer.flush().map_err(map_staging_io_error)?;
    let parts_blob = parts_writer
        .into_inner()
        .map_err(|error| map_staging_io_error(error.into_error()))?;

    super::sdk_multipart::normalize_parts(&mut metadata_parts)?;
    let (metadata, entrypoint) = parse_metadata_parts(metadata_parts)?;
    let mut names = BTreeSet::from([METADATA_PART.to_owned()]);
    for part in &mut staged_parts {
        normalize_module_name(&mut part.name)?;
        if !names.insert(part.name.clone()) {
            return Err(invalid());
        }
    }
    let Some((main_module, expected_type)) = entrypoint else {
        if !staged_parts.is_empty() {
            return Err(invalid());
        }
        drop(parts_blob);
        drop(parts_dir);
        lease.shrink_to(0);
        return Ok(ReadyWorkerUpload {
            metadata,
            bundle: None,
            _lease: Some(lease),
        });
    };

    let referenced_parts = collect_referenced_parts(&metadata)?;
    let mut modules = Vec::with_capacity(staged_parts.len());
    for part in staged_parts {
        let module_type = module_type(part.content_type.as_deref())?;
        if part.name == main_module && module_type != expected_type {
            return Err(invalid());
        }
        if expected_type == ModuleType::CommonJsModule
            && part.name != main_module
            && module_type != ModuleType::SourceMap
            && referenced_parts.get(part.name.as_str()) != Some(&module_type)
        {
            return Err(invalid());
        }
        modules.push(StagedModuleInput {
            name: part.name,
            module_type,
            offset: part.offset,
            size: part.size,
            sha256: part.sha256,
        });
    }

    // Account for temporary overlap (module bytes + 12-byte bundle header + tight manifest bound)
    // while streaming parts into the canonical staged bundle.
    let bundle_overhead =
        estimated_bundle_overhead(&main_module, &modules, limits.max_manifest_bytes)?;
    let overlap_bytes = module_total
        .checked_add(bundle_overhead)
        .ok_or_else(too_large)?;
    lease.reserve(overlap_bytes)?;
    let staging_dir = staging_dir.to_path_buf();
    // Move `lease` and `parts_dir` into the blocking task so request cancellation or timeout
    // cannot release permits, byte reservations, or staging files before assembly stops.
    let (staged, lease) = tokio::task::spawn_blocking(move || {
        let mut lease = lease;
        let staged = StagedBundle::build_from_staged_blob(
            &main_module,
            modules,
            parts_blob,
            limits,
            &staging_dir,
        )?;
        drop(parts_dir);
        lease.shrink_to(usize::try_from(staged.size()).unwrap_or(usize::MAX));
        Ok::<_, PlatformError>((staged, lease))
    })
    .await
    .map_err(|_| {
        PlatformError::new(
            ErrorCode::ArtifactUnavailable,
            "failed to assemble staged Worker bundle",
        )
    })??;
    Ok(ReadyWorkerUpload {
        metadata,
        bundle: Some(UploadedBundle::Staged(staged)),
        _lease: Some(lease),
    })
}

/// Incrementally read and bound a Worker multipart request in memory (test helper).
#[cfg(test)]
pub(crate) async fn parse_worker_upload(
    mut multipart: Multipart,
    limits: BundleLimits,
) -> Result<ParsedWorkerUpload, PlatformError> {
    let mut module_total = 0_usize;
    let mut metadata_total = 0_usize;
    let mut module_count = 0_usize;
    let mut metadata_field_count = 0_usize;
    let mut parts = Vec::new();
    while let Some(mut field) = multipart.next_field().await.map_err(|_| invalid())? {
        let name = field.name().ok_or_else(invalid)?.to_owned();
        let is_metadata = name == METADATA_PART || name.starts_with("metadata[");
        if is_metadata {
            metadata_field_count = metadata_field_count.checked_add(1).ok_or_else(too_large)?;
            if metadata_field_count > MAX_SDK_METADATA_FIELDS {
                return Err(too_large());
            }
            super::sdk_multipart::validate_metadata_field_name(&name)?;
        } else {
            module_count = module_count.checked_add(1).ok_or_else(too_large)?;
            if module_count > limits.max_modules {
                return Err(too_large());
            }
            validate_part_name(&name)?;
        }
        let file_name = field.file_name().map(ToOwned::to_owned);
        if file_name.as_ref().is_some_and(|value| {
            value.len() > MAX_MODULE_PART_NAME_BYTES || value.chars().any(char::is_control)
        }) {
            return Err(invalid());
        }
        validate_part_headers(field.headers(), is_metadata)?;
        let content_type = field.content_type().map(ToOwned::to_owned);
        let mut bytes = Vec::new();
        while let Some(chunk) = field.chunk().await.map_err(|_| invalid())? {
            let aggregate = if is_metadata {
                &mut metadata_total
            } else {
                &mut module_total
            };
            *aggregate = aggregate.checked_add(chunk.len()).ok_or_else(too_large)?;
            // A part never exceeds its aggregate, so one module may use the whole module budget.
            let aggregate_limit = if is_metadata {
                MAX_METADATA_BYTES
            } else {
                limits.max_total_module_bytes
            };
            if *aggregate > aggregate_limit {
                return Err(too_large());
            }
            bytes.extend_from_slice(&chunk);
        }
        parts.push(RawPart {
            name,
            file_name,
            content_type,
            bytes,
        });
    }
    super::sdk_multipart::normalize_parts(&mut parts)?;
    parse_parts(parts, limits)
}

fn validate_part_headers(
    headers: &axum::http::HeaderMap,
    is_metadata: bool,
) -> Result<(), PlatformError> {
    let header_bytes = headers.iter().try_fold(0_usize, |total, (name, value)| {
        total
            .checked_add(name.as_str().len())
            .and_then(|total| total.checked_add(value.as_bytes().len()))
            .and_then(|total| total.checked_add(4))
    });
    let variable_header_bytes = if is_metadata {
        MAX_SDK_FIELD_NAME_BYTES
    } else {
        MAX_MODULE_PART_NAME_BYTES * 2
    };
    if header_bytes.is_none_or(|value| value > MAX_PART_FIXED_WIRE_BYTES + variable_header_bytes) {
        return Err(too_large());
    }
    Ok(())
}

fn parse_metadata_parts(
    mut metadata_parts: Vec<RawPart>,
) -> Result<(WorkerUploadMetadata, Option<(String, ModuleType)>), PlatformError> {
    if metadata_parts.len() != 1 || metadata_parts[0].name != METADATA_PART {
        return Err(invalid());
    }
    let metadata_part = metadata_parts.remove(0);
    if !metadata_part
        .content_type
        .as_deref()
        .is_none_or(super::json::valid_json_content_type)
        || metadata_part.bytes.is_empty()
        || metadata_part.bytes.len() > MAX_METADATA_BYTES
    {
        return Err(invalid());
    }
    let mut metadata: WorkerUploadMetadata =
        serde_json::from_slice(&metadata_part.bytes).map_err(|_| invalid())?;
    for name in metadata
        .main_module
        .iter_mut()
        .chain(metadata.body_part.iter_mut())
    {
        normalize_module_name(name)?;
    }
    for binding in &mut metadata.bindings {
        match binding {
            super::model::WorkerUploadBinding::WasmModule { part, .. }
            | super::model::WorkerUploadBinding::TextBlob { part, .. }
            | super::model::WorkerUploadBinding::DataBlob { part, .. } => {
                normalize_module_name(part)?;
            }
            _ => {}
        }
    }
    validate_metadata(&metadata)?;
    let entrypoint = match (&metadata.main_module, &metadata.body_part) {
        (Some(main), None) => Some((
            main.clone(),
            if main.ends_with(".py") {
                ModuleType::Python
            } else {
                ModuleType::EsModule
            },
        )),
        (None, Some(main)) => Some((main.clone(), ModuleType::CommonJsModule)),
        (None, None) if metadata.assets.is_some() => None,
        _ => return Err(invalid()),
    };
    Ok((metadata, entrypoint))
}

fn collect_referenced_parts(
    metadata: &WorkerUploadMetadata,
) -> Result<std::collections::BTreeMap<&str, ModuleType>, PlatformError> {
    let mut referenced_parts = std::collections::BTreeMap::new();
    for (part, module_type) in metadata
        .bindings
        .iter()
        .filter_map(|binding| binding.part())
    {
        if referenced_parts.insert(part, module_type).is_some() {
            return Err(invalid());
        }
    }
    Ok(referenced_parts)
}

#[cfg(test)]
fn parse_parts(
    mut parts: Vec<RawPart>,
    limits: BundleLimits,
) -> Result<ParsedWorkerUpload, PlatformError> {
    let mut names = BTreeSet::new();
    for part in &mut parts {
        if part.name != METADATA_PART {
            normalize_module_name(&mut part.name)?;
        }
        if !names.insert(part.name.clone()) {
            return Err(invalid());
        }
    }
    if parts
        .iter()
        .filter(|part| part.name == METADATA_PART)
        .count()
        != 1
    {
        return Err(invalid());
    }
    let metadata_index = parts
        .iter()
        .position(|part| part.name == METADATA_PART)
        .ok_or_else(invalid)?;
    let metadata_part = parts.remove(metadata_index);
    let (metadata, entrypoint) = parse_metadata_parts(vec![metadata_part])?;
    let Some((main_module, expected_type)) = entrypoint else {
        if !parts.is_empty() {
            return Err(invalid());
        }
        return Ok(ParsedWorkerUpload {
            metadata,
            bundle: None,
        });
    };
    let referenced_parts = collect_referenced_parts(&metadata)?;
    let mut modules = Vec::with_capacity(parts.len());
    for part in parts {
        let module_type = module_type(part.content_type.as_deref())?;
        if part.name == main_module && module_type != expected_type {
            return Err(invalid());
        }
        if expected_type == ModuleType::CommonJsModule
            && part.name != main_module
            && module_type != ModuleType::SourceMap
            && referenced_parts.get(part.name.as_str()) != Some(&module_type)
        {
            return Err(invalid());
        }
        modules.push(ModuleInput {
            name: part.name,
            module_type,
            bytes: part.bytes,
        });
    }
    let bundle = CanonicalBundle::build(&main_module, modules, limits)?;
    Ok(ParsedWorkerUpload {
        metadata,
        bundle: Some(bundle),
    })
}

fn estimated_bundle_overhead(
    main_module: &str,
    modules: &[StagedModuleInput],
    max_manifest_bytes: usize,
) -> Result<usize, PlatformError> {
    let mut manifest_upper = main_module.len().saturating_mul(6).saturating_add(128);
    for module in modules {
        manifest_upper = manifest_upper
            .saturating_add(module.name.len().saturating_mul(6))
            .saturating_add(192);
    }
    let manifest_bound = manifest_upper.min(max_manifest_bytes);
    12_usize.checked_add(manifest_bound).ok_or_else(too_large)
}

fn validate_metadata(metadata: &WorkerUploadMetadata) -> Result<(), PlatformError> {
    if metadata.compatibility_date.len() > 32
        || metadata.compatibility_flags.len() > 64
        || metadata
            .compatibility_flags
            .iter()
            .any(|flag| flag.len() > 128)
        || metadata.bindings.len() > MAX_METADATA_BINDINGS
        || metadata.keep_bindings.len() > 32
        || metadata.annotations.len() > 16
    {
        return Err(too_large());
    }
    if metadata
        .code_update_strategy
        .is_some_and(|strategy| !strategy.is_valid())
    {
        return Err(invalid());
    }
    if let Some(exports) = &metadata.exports {
        for (name, export) in exports {
            if name != "default" {
                validate_binding_name(name)?;
            }
            if let super::model::WorkerUploadExport::Workflow {
                name: workflow_name,
            } = export
            {
                open_compute_core::workflow::validate_workflow_name(workflow_name)?;
            }
        }
    }
    let mut names = BTreeSet::new();
    for binding in &metadata.bindings {
        validate_binding_name(binding.name())?;
        if !names.insert(binding.name()) || binding.has_unsupported_options() {
            return Err(invalid());
        }
    }
    for kind in &metadata.keep_bindings {
        if !supported_inherited_binding_kind(kind) {
            return Err(invalid());
        }
    }
    if metadata.annotations.iter().any(|(name, value)| {
        !matches!(name.as_str(), "workers/tag" | "workers/message")
            || value.is_empty()
            || value.len() > 1_000
            || value.chars().any(char::is_control)
    }) {
        return Err(PlatformError::new(
            ErrorCode::BindingCapabilityUnsupported,
            "Worker Version annotations are unsupported",
        ));
    }
    if let Some(assets) = &metadata.assets {
        if assets.jwt.is_empty() || assets.jwt.len() > 16 * 1024 {
            return Err(invalid());
        }
        validate_assets_config(&assets.config)?;
    }
    if let Some(observability) = &metadata.observability {
        validate_sampling_rate(observability.head_sampling_rate)?;
        if let Some(logs) = &observability.logs {
            validate_sampling_rate(logs.head_sampling_rate)?;
            if !logs.destinations.is_empty() {
                return Err(PlatformError::new(
                    ErrorCode::BindingCapabilityUnsupported,
                    "Workers Logs destinations are unsupported",
                ));
            }
        }
        if let Some(traces) = &observability.traces
            && (traces.enabled.is_some_and(|value| value)
                || traces.persist.is_some_and(|value| value)
                || traces.head_sampling_rate.is_some()
                || !traces.destinations.is_empty())
        {
            return Err(PlatformError::new(
                ErrorCode::BindingCapabilityUnsupported,
                "Workers trace persistence is unsupported",
            ));
        }
    }
    Ok(())
}

fn validate_sampling_rate(value: Option<f64>) -> Result<(), PlatformError> {
    if value.is_none_or(|rate| rate.is_finite() && (0.0..=1.0).contains(&rate)) {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn validate_assets_config(
    config: &super::model::WorkerUploadAssetsConfig,
) -> Result<(), PlatformError> {
    if config.html_handling.as_deref().is_some_and(|value| {
        !matches!(
            value,
            "auto-trailing-slash" | "force-trailing-slash" | "drop-trailing-slash" | "none"
        )
    }) || config
        .not_found_handling
        .as_deref()
        .is_some_and(|value| !matches!(value, "none" | "404-page" | "single-page-application"))
        || config
            ._redirects
            .as_ref()
            .is_some_and(|value| value.len() > 2 * 1024 * 1024)
        || config
            ._headers
            .as_ref()
            .is_some_and(|value| value.len() > 2 * 1024 * 1024)
    {
        return Err(invalid());
    }
    match &config.run_worker_first {
        None | Some(serde_json::Value::Bool(_)) => Ok(()),
        Some(serde_json::Value::Array(values))
            if values.len() <= 256
                && values
                    .iter()
                    .all(|value| value.as_str().is_some_and(|value| value.len() <= 1_024)) =>
        {
            Ok(())
        }
        Some(_) => Err(invalid()),
    }
}

fn module_type(content_type: Option<&str>) -> Result<ModuleType, PlatformError> {
    let content_type = content_type
        .and_then(|value| value.split(';').next())
        .map(str::trim);
    match content_type {
        Some("application/javascript+module" | "text/javascript+module") => {
            Ok(ModuleType::EsModule)
        }
        Some("application/javascript" | "text/javascript") => Ok(ModuleType::CommonJsModule),
        Some("text/x-python") => Ok(ModuleType::Python),
        Some("application/wasm") => Ok(ModuleType::Wasm),
        Some("application/octet-stream") => Ok(ModuleType::Data),
        Some("application/source-map") => Ok(ModuleType::SourceMap),
        Some("text/plain") => Ok(ModuleType::Text),
        Some("application/json") => Ok(ModuleType::Json),
        _ => Err(invalid()),
    }
}

fn normalize_module_name(name: &mut String) -> Result<(), PlatformError> {
    validate_part_name(name)?;
    // cf/Vite prefixes split modules with ./; persisted bundles use canonical names.
    if name.starts_with("./") {
        name.drain(..2);
    }
    Ok(())
}

pub(super) fn validate_part_name(name: &str) -> Result<(), PlatformError> {
    let name = name.strip_prefix("./").unwrap_or(name);
    if name.is_empty()
        || name.len() > 1_024
        || name.starts_with('/')
        || name.starts_with("//")
        || name.contains('\\')
        || name.contains(':')
        || name.contains('\0')
        || name.chars().any(char::is_control)
        || name
            .split('/')
            .any(|segment| segment.is_empty() || matches!(segment, "." | ".."))
    {
        return Err(invalid());
    }
    Ok(())
}

fn supported_inherited_binding_kind(kind: &str) -> bool {
    matches!(
        kind,
        "plain_text"
            | "json"
            | "secret_text"
            | "secret_key"
            | "kv_namespace"
            | "r2_bucket"
            | "d1"
            | "vectorize"
            | "ai_search_namespace"
            | "ai_search"
            | "artifacts"
            | "ai"
            | "durable_object_namespace"
            | "queue"
            | "workflow"
            | "service"
            | "images"
            | "version_metadata"
            | "assets"
            | "wasm_module"
            | "text_blob"
            | "data_blob"
    )
}

fn validate_binding_name(name: &str) -> Result<(), PlatformError> {
    let valid = !name.is_empty()
        && name.len() <= 255
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$'))
        && name
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'$'));
    if valid { Ok(()) } else { Err(invalid()) }
}

pub(super) fn invalid() -> PlatformError {
    PlatformError::new(
        ErrorCode::BundleInvalid,
        "Worker multipart upload is invalid",
    )
}

pub(super) fn too_large() -> PlatformError {
    PlatformError::new(
        ErrorCode::BundleTooLarge,
        "Worker multipart upload exceeds limits",
    )
}

fn admission_busy(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::AdmissionBusy, message)
}

fn map_staging_io_error(error: std::io::Error) -> PlatformError {
    if error.kind() == std::io::ErrorKind::StorageFull || error.raw_os_error() == Some(28) {
        PlatformError::new(
            ErrorCode::StoragePressure,
            "insufficient disk space to stage Worker upload",
        )
    } else {
        PlatformError::new(
            ErrorCode::ArtifactUnavailable,
            "failed to stage Worker upload on disk",
        )
    }
}

#[cfg(test)]
mod tests;
