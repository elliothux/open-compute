//! Typed `workerd.lock.json` representation.
//!
//! Production binaries validate and pre-parse `packages/runtime/workerd.lock.json`
//! at build time in `crates/runtime/build.rs`. Runtime lock parsing from arbitrary
//! files is compiled only under `test` / `test-support`.

#[cfg(any(test, feature = "test-support"))]
#[path = "lock_schema.rs"]
mod lock_schema;

use open_compute_core::{ErrorCode, PlatformError};
use std::collections::BTreeMap;
use std::fmt::{Debug, Formatter};

/// Pinned workerd release lock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeLock {
    /// Current source-build pin schema version.
    pub schema_version: u32,
    /// Release tag, for example `v1.20260830.1`.
    pub release: String,
    /// workerd git revision that produced this release.
    pub revision: String,
    /// Source repository, upstream base, and recorded build inputs for this fork.
    pub source: RuntimeSourcePin,
    /// Exact `workerd --version` stdout, trimmed.
    pub expected_version_output: String,
    /// Compatibility date used only by platform-owned system Workers.
    pub system_compatibility_date: String,
    /// System-Worker-only flags. Never tenant configuration or capabilities.
    pub system_compatibility_flags: Vec<String>,
    /// Maximum compatibility date compiled into this exact binary.
    pub binary_maximum_compatibility_date: String,
    /// Deterministic compatibility catalog identity emitted by this exact binary.
    pub compatibility_catalog: CompatibilityCatalogPin,
    /// Required process flags, each starting with `--`.
    pub process_flags: Vec<String>,
    /// Platform-independent Pyodide bundle embedded for offline Python Workers.
    pub pyodide_bundle: PyodideBundlePin,
    /// Pinned `@cloudflare/workers-types` identity.
    pub workers_types: WorkersTypesPin,
    /// Pinned workers-sdk revision and tool versions.
    pub workers_sdk: WorkersSdkPin,
    /// OS/arch target map.
    pub targets: BTreeMap<String, RuntimeTarget>,
}

/// Provenance of the maintained native workerd fork.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeSourcePin {
    /// Authorized fork repository, without a trailing slash or `.git` suffix.
    pub repository: String,
    /// Immutable Cloudflare workerd revision on which the fork is based.
    pub upstream_base: String,
    /// Explicit compiler, SDK, container, Bazel, and build-option identities.
    pub build_inputs: BTreeMap<String, String>,
}

/// Immutable compatibility catalog identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompatibilityCatalogPin {
    /// Catalog JSON schema version.
    pub schema_version: u32,
    /// SHA-256 of the exact deterministic catalog bytes.
    pub sha256: String,
}

/// Immutable `@cloudflare/workers-types` pin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkersTypesPin {
    /// npm package version, for example `5.20260830.1`.
    pub version: String,
    /// Upstream gitHead for this workers-types release.
    pub git_head: String,
    /// SHA-256 of the npm package tarball.
    pub package_sha256: String,
    /// SHA-256 of the stable declaration AST source (`index.d.ts`).
    pub ast_sha256: String,
}

/// Immutable platform-independent Pyodide runtime bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PyodideBundlePin {
    /// Version identifier requested by the pinned workerd runtime.
    pub version: String,
    /// Decompressed bundle file name expected in workerd's bundle cache.
    pub file_name: String,
    /// Checked-in deterministic gzip archive name.
    pub archive_name: String,
    /// SHA-256 of the checked-in gzip bytes.
    pub archive_sha256: String,
    /// SHA-256 of the decompressed Cap'n Proto bundle.
    pub bundle_sha256: String,
}

/// Immutable workers-sdk pin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkersSdkPin {
    /// workers-sdk git revision.
    pub revision: String,
    /// Cloudflare CLI version qualified with this runtime and integration reference.
    pub cf_version: String,
    /// Vite plugin package version from that revision.
    pub vite_plugin_version: String,
}

/// Per-target immutable archive and binary hashes.
#[derive(Clone, PartialEq, Eq)]
pub struct RuntimeTarget {
    /// Archive file name.
    pub archive_name: String,
    /// Published fork archive URL.
    pub archive_url: String,
    /// SHA-256 of the compressed archive.
    pub archive_sha256: String,
    /// SHA-256 of the decompressed binary.
    pub binary_sha256: String,
}

impl Debug for RuntimeTarget {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeTarget")
            .field("archive_name", &self.archive_name)
            .field("archive_url", &self.archive_url)
            .field("archive_sha256", &self.archive_sha256)
            .field("binary_sha256", &self.binary_sha256)
            .finish()
    }
}

impl RuntimeLock {
    /// Parse lock JSON from bytes. Unknown fields, duplicate keys, and invalid schemas are rejected.
    #[cfg(any(test, feature = "test-support"))]
    pub fn parse(bytes: &[u8]) -> Result<Self, PlatformError> {
        let parsed = lock_schema::parse_lock_bytes(bytes)
            .map_err(|message| PlatformError::new(ErrorCode::RuntimeInvalid, message))?;
        Ok(Self::from(parsed))
    }

    /// Select the lock target for this process OS/arch.
    pub fn current_target(&self) -> Result<(&str, &RuntimeTarget), PlatformError> {
        let name = current_target_name()?;
        let target = self.targets.get(name).ok_or_else(|| {
            PlatformError::new(
                ErrorCode::RuntimeInvalid,
                "workerd lock does not include the current OS/arch target",
            )
        })?;
        Ok((name, target))
    }
}

#[cfg(any(test, feature = "test-support"))]
impl From<lock_schema::ParsedRuntimeLock> for RuntimeLock {
    fn from(parsed: lock_schema::ParsedRuntimeLock) -> Self {
        Self {
            schema_version: parsed.schema_version,
            release: parsed.release,
            revision: parsed.revision,
            source: RuntimeSourcePin {
                repository: parsed.source.repository,
                upstream_base: parsed.source.upstream_base,
                build_inputs: parsed.source.build_inputs,
            },
            expected_version_output: parsed.expected_version_output,
            system_compatibility_date: parsed.system_compatibility_date,
            system_compatibility_flags: parsed.system_compatibility_flags,
            binary_maximum_compatibility_date: parsed.binary_maximum_compatibility_date,
            compatibility_catalog: CompatibilityCatalogPin {
                schema_version: parsed.compatibility_catalog.schema_version,
                sha256: parsed.compatibility_catalog.sha256,
            },
            process_flags: parsed.process_flags,
            pyodide_bundle: PyodideBundlePin {
                version: parsed.pyodide_bundle.version,
                file_name: parsed.pyodide_bundle.file_name,
                archive_name: parsed.pyodide_bundle.archive_name,
                archive_sha256: parsed.pyodide_bundle.archive_sha256,
                bundle_sha256: parsed.pyodide_bundle.bundle_sha256,
            },
            workers_types: WorkersTypesPin {
                version: parsed.workers_types.version,
                git_head: parsed.workers_types.git_head,
                package_sha256: parsed.workers_types.package_sha256,
                ast_sha256: parsed.workers_types.ast_sha256,
            },
            workers_sdk: WorkersSdkPin {
                revision: parsed.workers_sdk.revision,
                cf_version: parsed.workers_sdk.cf_version,
                vite_plugin_version: parsed.workers_sdk.vite_plugin_version,
            },
            targets: parsed
                .targets
                .into_iter()
                .map(|(name, target)| {
                    (
                        name,
                        RuntimeTarget {
                            archive_name: target.archive_name,
                            archive_url: target.archive_url,
                            archive_sha256: target.archive_sha256,
                            binary_sha256: target.binary_sha256,
                        },
                    )
                })
                .collect(),
        }
    }
}

fn current_target_name() -> Result<&'static str, PlatformError> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("darwin-arm64"),
        ("macos", "x86_64") => Ok("darwin-x64"),
        ("linux", "x86_64") => Ok("linux-x64"),
        ("linux", "aarch64") => Ok("linux-arm64"),
        ("windows", "x86_64") => Ok("windows-x64"),
        _ => Err(PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "current OS/arch is not a supported workerd target",
        )),
    }
}

/// Load a lock file from an absolute regular path without following symlinks.
#[cfg(any(test, feature = "test-support"))]
pub fn load_runtime_lock(path: &std::path::Path) -> Result<(RuntimeLock, Vec<u8>), PlatformError> {
    use crate::fsutil::{
        MAX_LOCK_BYTES, read_regular_file_bounded, require_absolute, require_regular_file,
    };

    require_absolute(path)?;
    require_regular_file(path)?;
    let bytes = read_regular_file_bounded(path, MAX_LOCK_BYTES)?;
    Ok((RuntimeLock::parse(&bytes)?, bytes))
}

#[cfg(test)]
#[path = "lock_tests.rs"]
mod tests;
