//! Private `<data_dir>/assets/workerd` provisioning, content-addressed materialization, and GC.

use open_compute_artifacts::{ARTIFACT_KEY_VERSION, ArtifactCache, ArtifactRef, ArtifactStore};
use open_compute_core::{ErrorCode, PlatformError};
use open_compute_storage::PlatformStorage;
use open_compute_storage::assets::VersionAssetsRepository;
use open_compute_storage::fs as storage_fs;
use open_compute_storage::worker_repository::{VersionState, WorkerRepository};
use open_compute_workers::AssetManifestV1;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

const ASSETS_SUBDIR: &str = "assets";
const WORKERD_ASSETS_SUBDIR: &str = "workerd";
const TEMP_PREFIX: &str = ".tmp-";

/// Provision `<data_dir>/assets/workerd` as a private (`0700`) read-only disk root for `workerd`.
pub fn prepare_workerd_assets_dir(data_root: &Path) -> Result<PathBuf, PlatformError> {
    if !data_root.is_absolute() {
        return Err(assets_unavailable("data root must be absolute"));
    }
    let assets_root = data_root.join(ASSETS_SUBDIR);
    storage_fs::ensure_dir_secure(&assets_root)?;
    let workerd_dir = assets_root.join(WORKERD_ASSETS_SUBDIR);
    storage_fs::ensure_dir_secure(&workerd_dir)?;
    Ok(workerd_dir)
}

/// Atomically materialize one verified immutable Static Asset blob at `<assets_dir>/<sha256>`.
///
/// Validates the digest syntax and content hash before publishing via temp-file + rename so
/// `workerd`'s read-only `ASSETS_DISK` never observes partial writes or path traversal.
pub fn materialize_asset_bytes(
    assets_dir: &Path,
    sha256_hex: &str,
    bytes: &[u8],
) -> Result<PathBuf, PlatformError> {
    validate_sha256_hex(sha256_hex)?;
    let actual = hex::encode(Sha256::digest(bytes));
    if actual != sha256_hex {
        return Err(PlatformError::new(
            ErrorCode::AssetIntegrityError,
            "static asset bytes do not match declared SHA-256 digest",
        ));
    }
    let expected_len =
        u64::try_from(bytes.len()).map_err(|_| assets_unavailable("asset too large"))?;
    let target = assets_dir.join(sha256_hex);
    if is_materialized_file(&target, expected_len) {
        return Ok(target);
    }

    let tmp_name = format!(
        "{TEMP_PREFIX}{sha256_hex}-{}",
        uuid::Uuid::now_v7().simple()
    );
    let tmp_path = assets_dir.join(tmp_name);
    let write_result = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(assets_unavailable(
            "failed to write materialized static asset",
        ));
    }

    if let Err(err) = std::fs::rename(&tmp_path, &target) {
        let _ = std::fs::remove_file(&tmp_path);
        // Another concurrent materializer may have published the identical immutable blob first.
        if is_materialized_file(&target, expected_len) {
            return Ok(target);
        }
        let _ = err;
        return Err(assets_unavailable(
            "failed to publish materialized static asset",
        ));
    }
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(assets_dir) {
        let _ = dir.sync_all();
    }
    Ok(target)
}

/// Ensure one immutable Static Asset blob is materialized under `<assets_dir>/<sha256>`,
/// loading and verifying it from `ArtifactStore` (or `ArtifactCache`) if absent on disk.
///
/// Returns `Ok(true)` if the blob was newly materialized, or `Ok(false)` if already present.
pub async fn materialize_asset_from_store(
    assets_dir: &Path,
    artifacts: &ArtifactStore,
    cache: Option<&Arc<ArtifactCache>>,
    sha256_hex: &str,
    expected_size: u64,
) -> Result<bool, PlatformError> {
    validate_sha256_hex(sha256_hex)?;
    let target = assets_dir.join(sha256_hex);
    if is_materialized_file(&target, expected_size) {
        return Ok(false);
    }
    let artifact = ArtifactRef::new(ARTIFACT_KEY_VERSION, sha256_hex, expected_size)?;
    let bytes: Vec<u8> = match cache {
        Some(cache) => {
            let mut pinned = cache
                .acquire(artifacts, &artifact)
                .await
                .map_err(|error| map_asset_artifact_error(&error))?;
            pinned
                .read_all()
                .map_err(|error| map_asset_artifact_error(&error))?
        }
        None => artifacts
            .open(&artifact)
            .await
            .map_err(|error| map_asset_artifact_error(&error))?
            .to_vec(),
    };
    let dir = assets_dir.to_path_buf();
    let digest = sha256_hex.to_owned();
    tokio::task::spawn_blocking(move || materialize_asset_bytes(&dir, &digest, &bytes))
        .await
        .map_err(|_| assets_unavailable("static asset materialization task failed"))??;
    Ok(true)
}

/// Ensure every asset blob referenced by one `AssetManifestV1` is materialized in
/// `<data_root>/assets/workerd/<sha256>`.
pub async fn materialize_manifest_assets(
    data_root: &Path,
    artifacts: &ArtifactStore,
    cache: Option<&Arc<ArtifactCache>>,
    manifest: &AssetManifestV1,
) -> Result<u64, PlatformError> {
    let assets_dir = prepare_workerd_assets_dir(data_root)?;
    let mut unique = BTreeMap::<String, u64>::new();
    for entry in &manifest.entries {
        unique.insert(entry.sha256.clone(), entry.size);
    }
    let mut materialized = 0_u64;
    for (sha256, size) in unique {
        if materialize_asset_from_store(&assets_dir, artifacts, cache, &sha256, size).await? {
            materialized = materialized.saturating_add(1);
        }
    }
    Ok(materialized)
}

/// Ensure every immutable Static Asset blob referenced by any non-tombstoned Worker version
/// in the instance is materialized under `<data_root>/assets/workerd/<sha256>`.
pub async fn materialize_instance_assets(
    data_root: &Path,
    storage: &Arc<PlatformStorage>,
    artifacts: &ArtifactStore,
    cache: Option<&Arc<ArtifactCache>>,
) -> Result<u64, PlatformError> {
    let assets_dir = prepare_workerd_assets_dir(data_root)?;
    let storage_for_list = storage.clone();
    let blobs = tokio::task::spawn_blocking(move || {
        let instance_id = storage_for_list.identity().instance_id;
        let workers = WorkerRepository::new(storage_for_list.db());
        let assets_repo = VersionAssetsRepository::new(storage_for_list.db());
        let mut unique = BTreeMap::<String, u64>::new();
        for worker in workers.list_workers(instance_id)? {
            for version in workers.list_versions(instance_id, worker.id)? {
                if version.state == VersionState::Tombstoned {
                    continue;
                }
                for (digest, size) in assets_repo.list_asset_blobs(version.id)? {
                    unique.insert(hex::encode(digest), size);
                }
            }
        }
        Ok::<_, PlatformError>(unique)
    })
    .await
    .map_err(|_| assets_unavailable("static asset inventory task failed"))??;

    let mut materialized = 0_u64;
    for (sha256, size) in blobs {
        if materialize_asset_from_store(&assets_dir, artifacts, cache, &sha256, size).await? {
            materialized = materialized.saturating_add(1);
        }
    }
    if materialized > 0 {
        tracing::info!(
            materialized,
            "Materialized Static Asset blobs into workerd ASSETS_DISK directory"
        );
    }
    Ok(materialized)
}

/// Remove unreferenced immutable asset blobs (and expired staging temp files) from
/// `<data_root>/assets/workerd` without touching any digest present in `retained_sha256s`.
pub fn gc_unreferenced_workerd_assets(
    data_root: &Path,
    retained_sha256s: &HashSet<String>,
    grace_cutoff: SystemTime,
) -> Result<u64, PlatformError> {
    if !data_root.is_absolute() {
        return Err(assets_unavailable("data root must be absolute"));
    }
    let assets_dir = data_root.join(ASSETS_SUBDIR).join(WORKERD_ASSETS_SUBDIR);
    let Ok(meta) = std::fs::symlink_metadata(&assets_dir) else {
        return Ok(0);
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(assets_unavailable("workerd assets directory is invalid"));
    }
    let entries = std::fs::read_dir(&assets_dir)
        .map_err(|_| assets_unavailable("failed to inspect workerd assets directory"))?;
    let mut removed = 0_u64;
    for entry in entries {
        let entry = entry.map_err(|_| assets_unavailable("failed to read workerd assets entry"))?;
        let file_type = entry
            .file_type()
            .map_err(|_| assets_unavailable("failed to inspect workerd assets entry type"))?;
        if file_type.is_symlink() || !file_type.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let is_temp = name_str.starts_with(TEMP_PREFIX);
        let is_digest = is_valid_sha256_hex(name_str);
        if !is_temp && !is_digest {
            continue;
        }
        if is_digest && retained_sha256s.contains(name_str) {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::now());
        if modified > grace_cutoff {
            continue;
        }
        if std::fs::remove_file(entry.path()).is_ok() {
            removed = removed.saturating_add(1);
        }
    }
    Ok(removed)
}

fn is_materialized_file(path: &Path, expected_size: u64) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| {
        !meta.file_type().is_symlink() && meta.is_file() && meta.len() == expected_size
    })
}

fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn validate_sha256_hex(value: &str) -> Result<(), PlatformError> {
    if !is_valid_sha256_hex(value) {
        return Err(PlatformError::new(
            ErrorCode::AssetIntegrityError,
            "static asset SHA-256 digest is invalid",
        ));
    }
    Ok(())
}

fn map_asset_artifact_error(error: &PlatformError) -> PlatformError {
    match error.code() {
        ErrorCode::ArtifactIntegrityError | ErrorCode::CacheEntryCorrupt => PlatformError::new(
            ErrorCode::AssetIntegrityError,
            "static asset failed integrity verification",
        ),
        _ => PlatformError::new(
            ErrorCode::AssetStorageUnavailable,
            "static asset provider is unavailable",
        ),
    }
}

fn assets_unavailable(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::AssetStorageUnavailable, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn prepare_and_materialize_bytes_validates_hash_and_is_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let dir = prepare_workerd_assets_dir(temp.path()).unwrap();
        assert_eq!(dir, temp.path().join("assets").join("workerd"));
        assert!(dir.is_dir());

        let payload = b"hello static asset";
        let digest = hex::encode(Sha256::digest(payload));
        let path = materialize_asset_bytes(&dir, &digest, payload).unwrap();
        assert_eq!(path, dir.join(&digest));
        assert_eq!(std::fs::read(&path).unwrap(), payload);

        // Idempotent second call succeeds without error.
        let path2 = materialize_asset_bytes(&dir, &digest, payload).unwrap();
        assert_eq!(path2, path);

        // Tampered digest fails closed.
        let wrong_digest = "a".repeat(64);
        let err = materialize_asset_bytes(&dir, &wrong_digest, payload).unwrap_err();
        assert_eq!(err.code(), ErrorCode::AssetIntegrityError);

        // Path traversal digest fails closed.
        let err = materialize_asset_bytes(&dir, "../escape", payload).unwrap_err();
        assert_eq!(err.code(), ErrorCode::AssetIntegrityError);
    }

    #[test]
    fn gc_removes_only_unreferenced_expired_blobs_and_preserves_retained() {
        let temp = tempfile::tempdir().unwrap();
        let dir = prepare_workerd_assets_dir(temp.path()).unwrap();

        let keep_bytes = b"keep-v1";
        let keep_digest = hex::encode(Sha256::digest(keep_bytes));
        let keep_path = materialize_asset_bytes(&dir, &keep_digest, keep_bytes).unwrap();

        let drop_bytes = b"drop-orphan";
        let drop_digest = hex::encode(Sha256::digest(drop_bytes));
        let drop_path = materialize_asset_bytes(&dir, &drop_digest, drop_bytes).unwrap();

        let stale_tmp = dir.join(format!("{TEMP_PREFIX}stale"));
        std::fs::write(&stale_tmp, b"partial").unwrap();

        let retained = HashSet::from([keep_digest]);
        let future_cutoff = SystemTime::now() + Duration::from_secs(60);
        let removed =
            gc_unreferenced_workerd_assets(temp.path(), &retained, future_cutoff).unwrap();
        assert_eq!(removed, 2);
        assert!(keep_path.exists());
        assert!(!drop_path.exists());
        assert!(!stale_tmp.exists());
    }
}
