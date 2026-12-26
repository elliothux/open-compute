//! Canonical, length-framed `WorkerBundleV1` encoding.

use bytes::Bytes;
use open_compute_core::{ErrorCode, PlatformError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use unicode_normalization::UnicodeNormalization;

const MAGIC: &[u8; 8] = b"OCWB\0\x01\0\0";
const HEADER_BYTES: usize = 12;

/// Canonical artifact schema version.
pub const WORKER_BUNDLE_SCHEMA_VERSION: u32 = 1;

/// Structural version bundle limits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BundleLimits {
    /// Maximum canonical manifest bytes.
    pub max_manifest_bytes: usize,
    /// Maximum module count.
    pub max_modules: usize,
    /// Maximum raw module bytes across the bundle; one module may use all of it.
    pub max_total_module_bytes: usize,
    /// Maximum complete canonical artifact bytes.
    pub max_artifact_bytes: usize,
}

impl Default for BundleLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl BundleLimits {
    /// Default structural limits shared by bundle admission and bounded upload wires.
    ///
    /// Matches Cloudflare's official 64 MiB uncompressed module limit, with
    /// `max_artifact_bytes` derived as `max_total_module_bytes + max_manifest_bytes + 12`.
    pub const DEFAULT: Self = Self {
        max_manifest_bytes: 1024 * 1024,
        max_modules: 4096,
        max_total_module_bytes: 64 * 1024 * 1024,
        max_artifact_bytes: 64 * 1024 * 1024 + 1024 * 1024 + HEADER_BYTES,
    };

    /// Derive the canonical `WorkerBundleV1` artifact ceiling from module and manifest bounds.
    pub fn derived_artifact_bytes(
        max_total_module_bytes: usize,
        max_manifest_bytes: usize,
    ) -> Result<usize, PlatformError> {
        max_manifest_bytes
            .checked_add(HEADER_BYTES)
            .and_then(|overhead| max_total_module_bytes.checked_add(overhead))
            .ok_or_else(|| {
                PlatformError::new(
                    ErrorCode::LimitInvalid,
                    "Worker bundle limit overflows artifact size",
                )
            })
    }

    /// Build admission limits for a configured raw-module budget (`1..=64 MiB`).
    pub fn with_max_total_module_bytes(
        max_total_module_bytes: usize,
    ) -> Result<Self, PlatformError> {
        if max_total_module_bytes == 0
            || max_total_module_bytes > Self::DEFAULT.max_total_module_bytes
        {
            return Err(PlatformError::new(
                ErrorCode::LimitInvalid,
                "Worker total module byte limit must be within 1..=64 MiB",
            ));
        }
        let max_artifact_bytes =
            Self::derived_artifact_bytes(max_total_module_bytes, Self::DEFAULT.max_manifest_bytes)?;
        Ok(Self {
            max_total_module_bytes,
            max_artifact_bytes,
            ..Self::DEFAULT
        })
    }

    /// Build admission limits from `WorkersConfig.max_total_module_bytes`.
    pub fn from_config_max_total_module_bytes(
        max_total_module_bytes: u64,
    ) -> Result<Self, PlatformError> {
        let limit = usize::try_from(max_total_module_bytes).map_err(|_| {
            PlatformError::new(
                ErrorCode::LimitInvalid,
                "Worker total module byte limit is invalid",
            )
        })?;
        Self::with_max_total_module_bytes(limit)
    }

    /// Persisted-read ceiling: never narrower than [`Self::DEFAULT`], so lowering an
    /// instance's upload limit never breaks restart, rollback, cloning, or downloads
    /// of pre-existing larger versions.
    #[must_use]
    pub const fn persisted_read_limits(self) -> Self {
        let max_manifest_bytes = if self.max_manifest_bytes > Self::DEFAULT.max_manifest_bytes {
            self.max_manifest_bytes
        } else {
            Self::DEFAULT.max_manifest_bytes
        };
        let max_modules = if self.max_modules > Self::DEFAULT.max_modules {
            self.max_modules
        } else {
            Self::DEFAULT.max_modules
        };
        let max_total_module_bytes =
            if self.max_total_module_bytes > Self::DEFAULT.max_total_module_bytes {
                self.max_total_module_bytes
            } else {
                Self::DEFAULT.max_total_module_bytes
            };
        let max_artifact_bytes = if self.max_artifact_bytes > Self::DEFAULT.max_artifact_bytes {
            self.max_artifact_bytes
        } else {
            Self::DEFAULT.max_artifact_bytes
        };
        Self {
            max_manifest_bytes,
            max_modules,
            max_total_module_bytes,
            max_artifact_bytes,
        }
    }
}

/// Supported module representation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ModuleType {
    /// JavaScript ES module.
    EsModule,
    /// `CommonJS` module gated by compatibility policy.
    CommonJsModule,
    /// UTF-8 Python source loaded by workerd's official Python entrypoint.
    Python,
    /// UTF-8 text module.
    Text,
    /// Arbitrary data module.
    Data,
    /// JSON module.
    Json,
    /// WebAssembly module.
    Wasm,
    /// Verified source map retained in the immutable artifact but never exposed as a module.
    SourceMap,
}

/// Caller-provided module before canonicalization.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleInput {
    /// Logical module name, never a filesystem path.
    pub name: String,
    /// Module kind.
    pub module_type: ModuleType,
    /// Raw module bytes.
    pub bytes: Vec<u8>,
}

/// Caller-provided module already streamed sequentially into a shared temporary blob file.
pub struct StagedModuleInput {
    /// Logical module name, never a filesystem path.
    pub name: String,
    /// Module kind.
    pub module_type: ModuleType,
    /// Starting byte offset of this module inside the shared staging blob file.
    pub offset: u64,
    /// Exact raw byte length of this module inside the shared staging blob file.
    pub size: u64,
    /// Precomputed lowercase hex SHA-256 of the raw module bytes.
    pub sha256: String,
}

/// Canonical module descriptor stored in the manifest.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModuleManifest {
    /// Canonical logical name.
    pub name: String,
    /// Module kind.
    #[serde(rename = "type")]
    pub module_type: ModuleType,
    /// Lowercase SHA-256.
    pub sha256: String,
    /// Raw byte length.
    pub size: u64,
    /// Offset from the first byte after the manifest.
    pub offset: u64,
}

/// Canonical `WorkerBundleV1` manifest.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkerBundleManifest {
    /// Framing schema version.
    pub schema_version: u32,
    /// Main module name.
    pub main_module: String,
    /// Byte-wise sorted modules.
    pub modules: Vec<ModuleManifest>,
}

/// Verified canonical artifact and manifest.
#[derive(Clone, Eq, PartialEq)]
pub struct CanonicalBundle {
    bytes: Bytes,
    manifest: WorkerBundleManifest,
    sha256: [u8; 32],
    blob_offset: usize,
}

struct StagedTempDir(PathBuf);

impl Drop for StagedTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Verified canonical bundle retained in a private staging file.
///
/// The path is intentionally omitted from `Debug`; data-directory topology is
/// not part of a control-plane error or log contract. When created by
/// [`StagedBundle::build_from_files`], the backing staging directory is deleted
/// automatically when the last clone is dropped.
#[derive(Clone)]
pub struct StagedBundle {
    path: PathBuf,
    manifest: WorkerBundleManifest,
    sha256: [u8; 32],
    size: u64,
    _cleanup: Option<Arc<StagedTempDir>>,
}

impl PartialEq for StagedBundle {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path
            && self.manifest == other.manifest
            && self.sha256 == other.sha256
            && self.size == other.size
    }
}

impl Eq for StagedBundle {}

impl std::fmt::Debug for StagedBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StagedBundle")
            .field("sha256", &hex::encode(self.sha256))
            .field("size", &self.size)
            .field("manifest", &self.manifest)
            .finish()
    }
}

impl StagedBundle {
    /// Open and incrementally verify a canonical `WorkerBundleV1` file.
    pub fn open(path: PathBuf, limits: BundleLimits) -> Result<Self, PlatformError> {
        let file = File::open(&path).map_err(|_| invalid("version staging file is unavailable"))?;
        let metadata = file
            .metadata()
            .map_err(|_| invalid("version staging file is unavailable"))?;
        if !metadata.file_type().is_file() {
            return Err(invalid("version staging path is not a regular file"));
        }
        let size = metadata.len();
        if size > u64::try_from(limits.max_artifact_bytes).unwrap_or(u64::MAX) {
            return Err(too_large());
        }

        let mut reader = BufReader::new(file);
        let mut header = [0_u8; HEADER_BYTES];
        read_exact_bundle(&mut reader, &mut header, "bundle header is truncated")?;
        if &header[..8] != MAGIC {
            return Err(invalid("bundle magic or version is invalid"));
        }
        let manifest_len = u32::from_be_bytes(
            header[8..12]
                .try_into()
                .map_err(|_| invalid("bundle header is truncated"))?,
        ) as usize;
        if manifest_len == 0 || manifest_len > limits.max_manifest_bytes {
            return Err(too_large_or_invalid(manifest_len == 0));
        }
        let mut manifest_bytes = vec![0_u8; manifest_len];
        read_exact_bundle(
            &mut reader,
            &mut manifest_bytes,
            "bundle manifest is truncated",
        )?;
        let manifest = parse_manifest(&manifest_bytes, limits)?;
        let expected_module_bytes = manifest
            .modules
            .last()
            .and_then(|module| module.offset.checked_add(module.size))
            .ok_or_else(|| invalid("bundle module layout is invalid"))?;
        let expected_size = u64::try_from(HEADER_BYTES)
            .ok()
            .and_then(|value| value.checked_add(u64::try_from(manifest_len).ok()?))
            .and_then(|value| value.checked_add(expected_module_bytes))
            .ok_or_else(too_large)?;
        if expected_size != size {
            return Err(invalid("bundle is truncated or contains trailing bytes"));
        }

        let mut artifact_hasher = Sha256::new();
        artifact_hasher.update(header);
        artifact_hasher.update(&manifest_bytes);
        let mut scratch = vec![0_u8; 64 * 1024];
        for module in &manifest.modules {
            let mut remaining = module.size;
            let mut module_hasher = Sha256::new();
            let needs_utf8 = matches!(
                module.module_type,
                ModuleType::Python | ModuleType::Text | ModuleType::Json | ModuleType::SourceMap
            );
            let needs_json = matches!(module.module_type, ModuleType::Json | ModuleType::SourceMap);
            let mut utf8 = StreamingUtf8Validator::new();
            let mut json_bytes = if needs_json {
                Vec::with_capacity(usize::try_from(module.size).map_err(|_| too_large())?)
            } else {
                Vec::new()
            };
            while remaining != 0 {
                let take = scratch
                    .len()
                    .min(usize::try_from(remaining).unwrap_or(usize::MAX));
                let chunk = &mut scratch[..take];
                read_exact_bundle(&mut reader, chunk, "module bytes are truncated")?;
                artifact_hasher.update(&*chunk);
                module_hasher.update(&*chunk);
                if needs_utf8 {
                    utf8.push(chunk)?;
                }
                if needs_json {
                    json_bytes.extend_from_slice(chunk);
                }
                remaining -= u64::try_from(take).map_err(|_| too_large())?;
            }
            if hex::encode(module_hasher.finalize()) != module.sha256 {
                return Err(PlatformError::new(
                    ErrorCode::ArtifactIntegrityError,
                    "module digest does not match the canonical manifest",
                ));
            }
            if needs_utf8 {
                utf8.finish()?;
            }
            if needs_json && serde_json::from_slice::<serde_json::Value>(&json_bytes).is_err() {
                return Err(invalid("JSON module is invalid"));
            }
        }
        Ok(Self {
            path,
            manifest,
            sha256: artifact_hasher.finalize().into(),
            size,
            _cleanup: None,
        })
    }

    /// Stream pre-staged module slices from a single staging blob file into a canonical
    /// `WorkerBundleV1` file in `staging_dir`.
    ///
    /// Uses O(1) file descriptors regardless of module count (up to 4,096 modules) and keeps
    /// peak heap memory bounded to the canonical manifest plus a 64 KiB stream buffer.
    /// The returned `StagedBundle` owns its private temporary directory and deletes it on drop.
    pub fn build_from_staged_blob(
        main_module: &str,
        modules: Vec<StagedModuleInput>,
        mut parts_blob: File,
        limits: BundleLimits,
        staging_dir: &Path,
    ) -> Result<Self, PlatformError> {
        if modules.is_empty() || modules.len() > limits.max_modules {
            return Err(too_large_or_invalid(modules.is_empty()));
        }
        let canonical_main = canonical_module_name(main_module)?;
        let mut normalized = Vec::with_capacity(modules.len());
        let mut total = 0_usize;
        for module in modules {
            let name = canonical_module_name(&module.name)?;
            let size = usize::try_from(module.size).map_err(|_| too_large())?;
            total = total.checked_add(size).ok_or_else(too_large)?;
            if total > limits.max_total_module_bytes {
                return Err(too_large());
            }
            normalized.push(StagedModuleInput {
                name,
                module_type: module.module_type,
                offset: module.offset,
                size: module.size,
                sha256: module.sha256,
            });
        }
        normalized.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
        if normalized
            .windows(2)
            .any(|pair| pair[0].name.as_bytes() >= pair[1].name.as_bytes())
        {
            return Err(invalid("bundle contains duplicate module names"));
        }
        let main = normalized
            .iter()
            .find(|module| module.name == canonical_main)
            .ok_or_else(|| invalid("main module was not found"))?;
        validate_main_module(&main.name, main.module_type)?;

        let mut offset = 0_u64;
        let mut manifest_modules = Vec::with_capacity(normalized.len());
        for module in &normalized {
            manifest_modules.push(ModuleManifest {
                name: module.name.clone(),
                module_type: module.module_type,
                sha256: module.sha256.clone(),
                size: module.size,
                offset,
            });
            offset = offset.checked_add(module.size).ok_or_else(too_large)?;
        }
        let manifest = WorkerBundleManifest {
            schema_version: WORKER_BUNDLE_SCHEMA_VERSION,
            main_module: canonical_main,
            modules: manifest_modules,
        };
        let manifest_bytes = serde_json::to_vec(&manifest)
            .map_err(|_| invalid("bundle manifest could not be encoded"))?;
        if manifest_bytes.is_empty() || manifest_bytes.len() > limits.max_manifest_bytes {
            return Err(too_large_or_invalid(manifest_bytes.is_empty()));
        }
        let blob_offset = HEADER_BYTES
            .checked_add(manifest_bytes.len())
            .ok_or_else(too_large)?;
        let total_size = blob_offset.checked_add(total).ok_or_else(too_large)?;
        if total_size > limits.max_artifact_bytes {
            return Err(too_large());
        }
        let manifest_len = u32::try_from(manifest_bytes.len()).map_err(|_| too_large())?;

        std::fs::create_dir_all(staging_dir).map_err(map_staging_io_error)?;
        let dir_path = staging_dir.join(format!("oc-bundle-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&dir_path).map_err(map_staging_io_error)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&dir_path, std::fs::Permissions::from_mode(0o700))
                .map_err(map_staging_io_error)?;
        }
        let dir = StagedTempDir(dir_path);
        let bundle_path = dir.0.join("bundle.ocwb");
        let output_file = open_private_staging_file(&bundle_path)?;
        let mut writer = BufWriter::with_capacity(64 * 1024, output_file);
        let mut artifact_hasher = Sha256::new();
        let manifest_len_bytes = manifest_len.to_be_bytes();
        write_and_hash(&mut writer, &mut artifact_hasher, MAGIC)?;
        write_and_hash(&mut writer, &mut artifact_hasher, &manifest_len_bytes)?;
        write_and_hash(&mut writer, &mut artifact_hasher, &manifest_bytes)?;

        let mut scratch = vec![0_u8; 64 * 1024];
        for module in normalized {
            parts_blob
                .seek(SeekFrom::Start(module.offset))
                .map_err(|_| invalid("staged module blob is unavailable"))?;
            let needs_utf8 = matches!(
                module.module_type,
                ModuleType::Python | ModuleType::Text | ModuleType::Json | ModuleType::SourceMap
            );
            let needs_json = matches!(module.module_type, ModuleType::Json | ModuleType::SourceMap);
            let mut utf8 = StreamingUtf8Validator::new();
            let mut module_hasher = Sha256::new();
            let mut remaining = module.size;
            while remaining != 0 {
                let take = scratch
                    .len()
                    .min(usize::try_from(remaining).unwrap_or(usize::MAX));
                let chunk = &mut scratch[..take];
                read_exact_bundle(&mut parts_blob, chunk, "staged module bytes are truncated")?;
                if needs_utf8 {
                    utf8.push(chunk)?;
                }
                module_hasher.update(&*chunk);
                write_and_hash(&mut writer, &mut artifact_hasher, chunk)?;
                remaining -= u64::try_from(take).map_err(|_| too_large())?;
            }
            if hex::encode(module_hasher.finalize()) != module.sha256 {
                return Err(PlatformError::new(
                    ErrorCode::ArtifactIntegrityError,
                    "staged module digest changed before bundle assembly",
                ));
            }
            if needs_utf8 {
                utf8.finish()?;
            }
            if needs_json {
                parts_blob
                    .seek(SeekFrom::Start(module.offset))
                    .map_err(|_| invalid("staged module blob is unavailable"))?;
                let reader = BufReader::new((&parts_blob).take(module.size));
                if serde_json::from_reader::<_, serde_json::Value>(reader).is_err() {
                    return Err(invalid("JSON module is invalid"));
                }
            }
        }
        writer.flush().map_err(map_staging_io_error)?;
        let output_file = writer
            .into_inner()
            .map_err(|error| map_staging_io_error(error.into_error()))?;
        drop(output_file);

        Ok(Self {
            path: bundle_path,
            manifest,
            sha256: artifact_hasher.finalize().into(),
            size: u64::try_from(total_size).map_err(|_| too_large())?,
            _cleanup: Some(Arc::new(dir)),
        })
    }

    /// Private staging file containing the verified artifact.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Verified canonical manifest.
    #[must_use]
    pub const fn manifest(&self) -> &WorkerBundleManifest {
        &self.manifest
    }

    /// Whole-artifact SHA-256.
    #[must_use]
    pub const fn sha256(&self) -> [u8; 32] {
        self.sha256
    }

    /// Whole-artifact byte length.
    #[must_use]
    pub const fn size(&self) -> u64 {
        self.size
    }
}

impl std::fmt::Debug for CanonicalBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CanonicalBundle")
            .field("sha256", &hex::encode(self.sha256))
            .field("size", &self.bytes.len())
            .field("manifest", &self.manifest)
            .finish()
    }
}

impl CanonicalBundle {
    /// Canonicalize modules and produce the unique `WorkerBundleV1` byte representation.
    pub fn build(
        main_module: &str,
        modules: Vec<ModuleInput>,
        limits: BundleLimits,
    ) -> Result<Self, PlatformError> {
        if modules.is_empty() || modules.len() > limits.max_modules {
            return Err(too_large_or_invalid(modules.is_empty()));
        }
        let canonical_main = canonical_module_name(main_module)?;
        let mut normalized = Vec::with_capacity(modules.len());
        let mut total = 0_usize;
        for module in modules {
            let name = canonical_module_name(&module.name)?;
            total = total
                .checked_add(module.bytes.len())
                .ok_or_else(too_large)?;
            if total > limits.max_total_module_bytes {
                return Err(too_large());
            }
            validate_module_content(module.module_type, &module.bytes)?;
            normalized.push(ModuleInput {
                name,
                module_type: module.module_type,
                bytes: module.bytes,
            });
        }
        normalized.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
        if normalized
            .windows(2)
            .any(|pair| pair[0].name.as_bytes() >= pair[1].name.as_bytes())
        {
            return Err(invalid("bundle contains duplicate module names"));
        }
        let main = normalized
            .iter()
            .find(|module| module.name == canonical_main)
            .ok_or_else(|| invalid("main module was not found"))?;
        validate_main_module(&main.name, main.module_type)?;

        let mut offset = 0_u64;
        let mut manifest_modules = Vec::with_capacity(normalized.len());
        for module in &normalized {
            let size = u64::try_from(module.bytes.len()).map_err(|_| too_large())?;
            manifest_modules.push(ModuleManifest {
                name: module.name.clone(),
                module_type: module.module_type,
                sha256: hex::encode(Sha256::digest(&module.bytes)),
                size,
                offset,
            });
            offset = offset.checked_add(size).ok_or_else(too_large)?;
        }
        let manifest = WorkerBundleManifest {
            schema_version: WORKER_BUNDLE_SCHEMA_VERSION,
            main_module: canonical_main,
            modules: manifest_modules,
        };
        let manifest_bytes = serde_json::to_vec(&manifest)
            .map_err(|_| invalid("bundle manifest could not be encoded"))?;
        if manifest_bytes.is_empty() || manifest_bytes.len() > limits.max_manifest_bytes {
            return Err(too_large_or_invalid(manifest_bytes.is_empty()));
        }
        let blob_offset = HEADER_BYTES
            .checked_add(manifest_bytes.len())
            .ok_or_else(too_large)?;
        let total_size = blob_offset.checked_add(total).ok_or_else(too_large)?;
        if total_size > limits.max_artifact_bytes {
            return Err(too_large());
        }
        let manifest_len = u32::try_from(manifest_bytes.len()).map_err(|_| too_large())?;
        let mut bytes = Vec::with_capacity(total_size);
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&manifest_len.to_be_bytes());
        bytes.extend_from_slice(&manifest_bytes);
        for module in &normalized {
            bytes.extend_from_slice(&module.bytes);
        }
        let sha256 = Sha256::digest(&bytes).into();
        Ok(Self {
            bytes: Bytes::from(bytes),
            manifest,
            sha256,
            blob_offset,
        })
    }

    /// Parse and verify canonical framing, offsets, sizes, and all digests.
    pub fn parse(bytes: Vec<u8>, limits: BundleLimits) -> Result<Self, PlatformError> {
        if bytes.len() > limits.max_artifact_bytes {
            return Err(too_large());
        }
        if bytes.len() < HEADER_BYTES || &bytes[..8] != MAGIC {
            return Err(invalid("bundle magic or version is invalid"));
        }
        let manifest_len = u32::from_be_bytes(
            bytes[8..12]
                .try_into()
                .map_err(|_| invalid("bundle header is truncated"))?,
        ) as usize;
        if manifest_len == 0 || manifest_len > limits.max_manifest_bytes {
            return Err(too_large_or_invalid(manifest_len == 0));
        }
        let blob_offset = HEADER_BYTES
            .checked_add(manifest_len)
            .ok_or_else(too_large)?;
        let manifest_bytes = bytes
            .get(HEADER_BYTES..blob_offset)
            .ok_or_else(|| invalid("bundle manifest is truncated"))?;
        let manifest: WorkerBundleManifest = serde_json::from_slice(manifest_bytes)
            .map_err(|_| invalid("bundle manifest is invalid"))?;
        if serde_json::to_vec(&manifest).map_err(|_| invalid("bundle manifest is invalid"))?
            != manifest_bytes
        {
            return Err(invalid("bundle manifest is not canonical"));
        }
        if manifest.schema_version != WORKER_BUNDLE_SCHEMA_VERSION
            || manifest.modules.is_empty()
            || manifest.modules.len() > limits.max_modules
        {
            return Err(invalid("bundle schema or module count is invalid"));
        }
        let main = canonical_module_name(&manifest.main_module)?;
        if main != manifest.main_module {
            return Err(invalid("main module name is not canonical"));
        }
        let mut expected_offset = 0_u64;
        let mut prior: Option<&str> = None;
        let mut saw_main = false;
        for module in &manifest.modules {
            if canonical_module_name(&module.name)? != module.name {
                return Err(invalid("module name is not canonical"));
            }
            if prior.is_some_and(|name| name.as_bytes() >= module.name.as_bytes()) {
                return Err(invalid("module order or uniqueness is invalid"));
            }
            prior = Some(&module.name);
            if module.offset != expected_offset {
                return Err(invalid("module offsets are not contiguous"));
            }
            let size = usize::try_from(module.size).map_err(|_| too_large())?;
            if size > limits.max_total_module_bytes {
                return Err(too_large());
            }
            let start = blob_offset
                .checked_add(usize::try_from(module.offset).map_err(|_| too_large())?)
                .ok_or_else(too_large)?;
            let end = start.checked_add(size).ok_or_else(too_large)?;
            let raw = bytes
                .get(start..end)
                .ok_or_else(|| invalid("module bytes are truncated"))?;
            if hex::encode(Sha256::digest(raw)) != module.sha256 {
                return Err(PlatformError::new(
                    ErrorCode::ArtifactIntegrityError,
                    "module digest does not match the canonical manifest",
                ));
            }
            validate_module_content(module.module_type, raw)?;
            if module.name == manifest.main_module {
                validate_main_module(&module.name, module.module_type)?;
                saw_main = true;
            }
            expected_offset = expected_offset
                .checked_add(module.size)
                .ok_or_else(too_large)?;
        }
        let expected_end = blob_offset
            .checked_add(usize::try_from(expected_offset).map_err(|_| too_large())?)
            .ok_or_else(too_large)?;
        if !saw_main || expected_end != bytes.len() {
            return Err(invalid(
                "bundle has a missing main module or trailing bytes",
            ));
        }
        if usize::try_from(expected_offset).map_err(|_| too_large())?
            > limits.max_total_module_bytes
        {
            return Err(too_large());
        }
        let sha256 = Sha256::digest(&bytes).into();
        Ok(Self {
            bytes: Bytes::from(bytes),
            manifest,
            sha256,
            blob_offset,
        })
    }

    /// Re-check structural limits against a controller's configured bounds without re-hashing.
    pub fn validate_limits(&self, limits: BundleLimits) -> Result<(), PlatformError> {
        let manifest_len = self.blob_offset.saturating_sub(HEADER_BYTES);
        let module_bytes = self.bytes.len().saturating_sub(self.blob_offset);
        if self.bytes.len() > limits.max_artifact_bytes
            || manifest_len > limits.max_manifest_bytes
            || self.manifest.modules.len() > limits.max_modules
            || module_bytes > limits.max_total_module_bytes
        {
            return Err(too_large());
        }
        Ok(())
    }

    /// Canonical artifact bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Zero-copy shared handle to the canonical artifact bytes.
    #[must_use]
    pub fn bytes_shared(&self) -> Bytes {
        self.bytes.clone()
    }

    /// Consume into canonical artifact bytes.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes.into()
    }

    /// Verified manifest.
    #[must_use]
    pub const fn manifest(&self) -> &WorkerBundleManifest {
        &self.manifest
    }

    /// Whole artifact digest.
    #[must_use]
    pub const fn sha256(&self) -> [u8; 32] {
        self.sha256
    }

    /// Raw bytes for a manifest module.
    pub fn module_bytes(&self, module: &ModuleManifest) -> Result<&[u8], PlatformError> {
        let start = self
            .blob_offset
            .checked_add(usize::try_from(module.offset).map_err(|_| too_large())?)
            .ok_or_else(too_large)?;
        let end = start
            .checked_add(usize::try_from(module.size).map_err(|_| too_large())?)
            .ok_or_else(too_large)?;
        self.bytes
            .get(start..end)
            .ok_or_else(|| invalid("module range is outside the artifact"))
    }
}

fn validate_module_content(module_type: ModuleType, raw: &[u8]) -> Result<(), PlatformError> {
    if matches!(
        module_type,
        ModuleType::Python | ModuleType::Text | ModuleType::Json | ModuleType::SourceMap
    ) && std::str::from_utf8(raw).is_err()
    {
        return Err(invalid("Python, text and JSON modules must be valid UTF-8"));
    }
    if matches!(module_type, ModuleType::Json | ModuleType::SourceMap)
        && serde_json::from_slice::<serde_json::Value>(raw).is_err()
    {
        return Err(invalid("JSON module is invalid"));
    }
    Ok(())
}

fn parse_manifest(
    manifest_bytes: &[u8],
    limits: BundleLimits,
) -> Result<WorkerBundleManifest, PlatformError> {
    let manifest: WorkerBundleManifest = serde_json::from_slice(manifest_bytes)
        .map_err(|_| invalid("bundle manifest is invalid"))?;
    if serde_json::to_vec(&manifest).map_err(|_| invalid("bundle manifest is invalid"))?
        != manifest_bytes
    {
        return Err(invalid("bundle manifest is not canonical"));
    }
    if manifest.schema_version != WORKER_BUNDLE_SCHEMA_VERSION
        || manifest.modules.is_empty()
        || manifest.modules.len() > limits.max_modules
    {
        return Err(invalid("bundle schema or module count is invalid"));
    }
    if canonical_module_name(&manifest.main_module)? != manifest.main_module {
        return Err(invalid("main module name is not canonical"));
    }
    let mut expected_offset = 0_u64;
    let mut prior: Option<&str> = None;
    let mut saw_main = false;
    for module in &manifest.modules {
        if canonical_module_name(&module.name)? != module.name {
            return Err(invalid("module name is not canonical"));
        }
        if prior.is_some_and(|name| name.as_bytes() >= module.name.as_bytes()) {
            return Err(invalid("module order or uniqueness is invalid"));
        }
        prior = Some(&module.name);
        if module.offset != expected_offset {
            return Err(invalid("module offsets are not contiguous"));
        }
        let module_size = usize::try_from(module.size).map_err(|_| too_large())?;
        if module_size > limits.max_total_module_bytes {
            return Err(too_large());
        }
        if module.name == manifest.main_module {
            validate_main_module(&module.name, module.module_type)?;
            saw_main = true;
        }
        expected_offset = expected_offset
            .checked_add(module.size)
            .ok_or_else(too_large)?;
    }
    if !saw_main {
        return Err(invalid("bundle main module was not found"));
    }
    if usize::try_from(expected_offset).map_err(|_| too_large())? > limits.max_total_module_bytes {
        return Err(too_large());
    }
    Ok(manifest)
}

fn read_exact_bundle(
    reader: &mut impl Read,
    bytes: &mut [u8],
    message: &'static str,
) -> Result<(), PlatformError> {
    reader.read_exact(bytes).map_err(|_| invalid(message))
}

fn validate_main_module(name: &str, module_type: ModuleType) -> Result<(), PlatformError> {
    if !matches!(
        module_type,
        ModuleType::EsModule | ModuleType::CommonJsModule | ModuleType::Python
    ) || name.ends_with(".py") != (module_type == ModuleType::Python)
    {
        return Err(invalid(
            "main module must be JavaScript or a Python .py module",
        ));
    }
    Ok(())
}

fn canonical_module_name(name: &str) -> Result<String, PlatformError> {
    if name.is_empty()
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains('\\')
        || name.chars().any(char::is_control)
    {
        return Err(invalid("module name is not canonical"));
    }
    let normalized: String = name.nfc().collect();
    if normalized.len() > 512
        || normalized
            .split('/')
            .any(|segment| segment.is_empty() || matches!(segment, "." | ".."))
    {
        return Err(invalid("module name is not canonical"));
    }
    Ok(normalized)
}

fn too_large_or_invalid(empty: bool) -> PlatformError {
    if empty {
        invalid("bundle must contain at least one module")
    } else {
        too_large()
    }
}

fn too_large() -> PlatformError {
    PlatformError::new(
        ErrorCode::BundleTooLarge,
        "bundle exceeds a configured structural limit",
    )
}

fn invalid(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::BundleInvalid, message)
}

struct StreamingUtf8Validator {
    pending: [u8; 4],
    pending_len: usize,
}

impl StreamingUtf8Validator {
    const fn new() -> Self {
        Self {
            pending: [0; 4],
            pending_len: 0,
        }
    }

    fn push(&mut self, mut chunk: &[u8]) -> Result<(), PlatformError> {
        if self.pending_len != 0 {
            while self.pending_len < 4 && !chunk.is_empty() {
                self.pending[self.pending_len] = chunk[0];
                self.pending_len += 1;
                chunk = &chunk[1..];
                match std::str::from_utf8(&self.pending[..self.pending_len]) {
                    Ok(_) => {
                        self.pending_len = 0;
                        break;
                    }
                    Err(error) if error.error_len().is_none() => {}
                    Err(_) => {
                        return Err(invalid("Python, text and JSON modules must be valid UTF-8"));
                    }
                }
            }
            if self.pending_len == 4 {
                return Err(invalid("Python, text and JSON modules must be valid UTF-8"));
            }
        }
        if chunk.is_empty() {
            return Ok(());
        }
        match std::str::from_utf8(chunk) {
            Ok(_) => Ok(()),
            Err(error) => {
                if error.error_len().is_some() {
                    return Err(invalid("Python, text and JSON modules must be valid UTF-8"));
                }
                let tail = &chunk[error.valid_up_to()..];
                if tail.len() > 3 {
                    return Err(invalid("Python, text and JSON modules must be valid UTF-8"));
                }
                self.pending[..tail.len()].copy_from_slice(tail);
                self.pending_len = tail.len();
                Ok(())
            }
        }
    }

    fn finish(self) -> Result<(), PlatformError> {
        if self.pending_len == 0 {
            Ok(())
        } else {
            Err(invalid("Python, text and JSON modules must be valid UTF-8"))
        }
    }
}

fn open_private_staging_file(path: &Path) -> Result<File, PlatformError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path).map_err(map_staging_io_error)
}

fn write_and_hash(
    writer: &mut impl Write,
    hasher: &mut Sha256,
    bytes: &[u8],
) -> Result<(), PlatformError> {
    writer.write_all(bytes).map_err(map_staging_io_error)?;
    hasher.update(bytes);
    Ok(())
}

fn map_staging_io_error(error: std::io::Error) -> PlatformError {
    if error.kind() == std::io::ErrorKind::StorageFull || error.raw_os_error() == Some(28) {
        PlatformError::new(
            ErrorCode::StoragePressure,
            "insufficient disk space to stage Worker bundle",
        )
    } else {
        PlatformError::new(
            ErrorCode::ArtifactUnavailable,
            "failed to stage Worker bundle on disk",
        )
    }
}

#[cfg(test)]
mod bundle_build_tests {
    use super::*;

    #[test]
    fn build_matches_parse_bytes_and_digest_and_enforces_limits() {
        let large_js = format!("export const data = \"{}\";\n", "a".repeat(256 * 1024));
        let built = CanonicalBundle::build(
            "index.js",
            vec![
                ModuleInput {
                    name: "z.json".to_owned(),
                    module_type: ModuleType::Json,
                    bytes: br#"{"ok":true}"#.to_vec(),
                },
                ModuleInput {
                    name: "index.js".to_owned(),
                    module_type: ModuleType::EsModule,
                    bytes: large_js.into_bytes(),
                },
            ],
            BundleLimits::DEFAULT,
        )
        .unwrap();
        let parsed = CanonicalBundle::parse(built.bytes().to_vec(), BundleLimits::DEFAULT).unwrap();
        assert_eq!(built.bytes(), parsed.bytes());
        assert_eq!(built.sha256(), parsed.sha256());
        assert_eq!(built.manifest(), parsed.manifest());
        assert_eq!(built.bytes_shared().as_ref(), built.bytes());
        assert!(built.validate_limits(BundleLimits::DEFAULT).is_ok());
        assert_eq!(
            built
                .validate_limits(BundleLimits {
                    max_modules: 1,
                    ..BundleLimits::DEFAULT
                })
                .unwrap_err()
                .code(),
            ErrorCode::BundleTooLarge
        );
        let mut corrupt = built.bytes().to_vec();
        *corrupt.last_mut().unwrap() ^= 0xff;
        assert_eq!(
            CanonicalBundle::parse(corrupt, BundleLimits::DEFAULT)
                .unwrap_err()
                .code(),
            ErrorCode::ArtifactIntegrityError
        );
    }

    #[test]
    fn staged_build_from_staged_blob_matches_canonical_bundle_and_cleans_up_on_drop() {
        let staging_root = tempfile::tempdir().unwrap();
        let mut text_bytes = vec![b'a'; 64 * 1024 - 2];
        // Split a 4-byte UTF-8 sequence across the 64 KiB streaming chunk boundary.
        text_bytes.extend_from_slice("🚀ok".as_bytes());
        let js_bytes = b"export default { fetch() { return new Response('ok'); } };".to_vec();
        let json_bytes = br#"{"version":3}"#.to_vec();

        let mut blob = tempfile::tempfile_in(staging_root.path()).unwrap();
        let mut offset = 0_u64;
        let mut add_staged =
            |name: &str, module_type: ModuleType, data: &[u8]| -> StagedModuleInput {
                let start = offset;
                blob.write_all(data).unwrap();
                offset += data.len() as u64;
                StagedModuleInput {
                    name: name.to_owned(),
                    module_type,
                    offset: start,
                    size: data.len() as u64,
                    sha256: hex::encode(Sha256::digest(data)),
                }
            };
        let staged_inputs = vec![
            add_staged("notes.txt", ModuleType::Text, &text_bytes),
            add_staged("index.js.map", ModuleType::SourceMap, &json_bytes),
            add_staged("index.js", ModuleType::EsModule, &js_bytes),
        ];

        let staged = StagedBundle::build_from_staged_blob(
            "index.js",
            staged_inputs,
            blob,
            BundleLimits::DEFAULT,
            staging_root.path(),
        )
        .unwrap();
        let canonical = CanonicalBundle::build(
            "index.js",
            vec![
                ModuleInput {
                    name: "notes.txt".to_owned(),
                    module_type: ModuleType::Text,
                    bytes: text_bytes,
                },
                ModuleInput {
                    name: "index.js.map".to_owned(),
                    module_type: ModuleType::SourceMap,
                    bytes: json_bytes,
                },
                ModuleInput {
                    name: "index.js".to_owned(),
                    module_type: ModuleType::EsModule,
                    bytes: js_bytes,
                },
            ],
            BundleLimits::DEFAULT,
        )
        .unwrap();

        assert_eq!(staged.sha256(), canonical.sha256());
        assert_eq!(staged.manifest(), canonical.manifest());
        assert_eq!(staged.size(), canonical.bytes().len() as u64);
        assert_eq!(std::fs::read(staged.path()).unwrap(), canonical.bytes());
        let staged_path = staged.path().to_path_buf();
        assert!(staged_path.exists());
        drop(staged);
        assert!(!staged_path.exists());
    }
}
