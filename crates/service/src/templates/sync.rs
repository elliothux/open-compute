//! Explicit ETag-based template catalog synchronization with signature verification,
//! version monotonicity, atomic disk swap, and safe fallback to the embedded snapshot.

use super::catalog::{CatalogSource, MAX_CATALOG_BYTES, TemplateCatalog, TemplateSyncResult};
use super::verify::verify_ed25519_base64;
use open_compute_core::{ErrorCode, PlatformError};
use reqwest::header::{ETAG, IF_NONE_MATCH};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const SYNC_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_SIG_BYTES: usize = 4096;

/// Persisted synced catalog state inside an instance/cache directory.
///
/// Each verified snapshot lives in `generations/<version>-<uuid>/` containing its paired
/// `catalog.json`, `catalog.json.sig`, and optional `catalog.etag`. The `current` pointer file
/// is atomically replaced only after the complete generation is flushed to disk.
#[derive(Clone, Debug)]
pub(crate) struct CatalogCachePaths {
    pub(crate) root_dir: PathBuf,
    pub(crate) generations_dir: PathBuf,
    pub(crate) current_pointer: PathBuf,
}

impl CatalogCachePaths {
    pub(crate) fn in_dir(root: &Path) -> Self {
        let root_dir = root.join("templates-catalog");
        Self {
            generations_dir: root_dir.join("generations"),
            current_pointer: root_dir.join("current"),
            root_dir,
        }
    }

    pub(crate) fn active_generation_dir(&self) -> Option<PathBuf> {
        let raw = read_bounded_file(&self.current_pointer, 128).ok()?;
        let name = std::str::from_utf8(&raw).ok()?.trim();
        if !valid_generation_name(name) {
            return None;
        }
        let gen_dir = self.generations_dir.join(name);
        let meta = fs::symlink_metadata(&gen_dir).ok()?;
        if !meta.is_dir() || open_compute_host::is_reparse_point(&meta) {
            return None;
        }
        Some(gen_dir)
    }

    pub(crate) fn read_etag(&self) -> Option<String> {
        let gen_dir = self.active_generation_dir()?;
        let bytes = read_bounded_file(&gen_dir.join("catalog.etag"), 256).ok()?;
        std::str::from_utf8(&bytes)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty() && value.len() <= 256)
    }
}

/// Load a previously synced catalog if present and cryptographically verified,
/// otherwise fall back to the verified embedded catalog snapshot.
pub(crate) fn load_verified_catalog(
    embedded_json: &[u8],
    embedded_sig: &str,
    public_key: &[u8; 32],
    cache: Option<&CatalogCachePaths>,
) -> Result<(TemplateCatalog, CatalogSource), PlatformError> {
    verify_ed25519_base64(public_key, embedded_json, embedded_sig)?;
    let embedded = TemplateCatalog::parse_and_validate(embedded_json)?;

    if let Some(paths) = cache
        && let Some(gen_dir) = paths.active_generation_dir()
        && let Ok(cached_json) = read_bounded_file(&gen_dir.join("catalog.json"), MAX_CATALOG_BYTES)
        && let Ok(cached_sig_bytes) =
            read_bounded_file(&gen_dir.join("catalog.json.sig"), MAX_SIG_BYTES)
        && let Ok(cached_sig) = std::str::from_utf8(&cached_sig_bytes)
        && verify_ed25519_base64(public_key, &cached_json, cached_sig).is_ok()
        && let Ok(synced) = TemplateCatalog::parse_and_validate(&cached_json)
        && synced.catalog_version >= embedded.catalog_version
    {
        return Ok((synced, CatalogSource::Synced));
    }

    Ok((embedded, CatalogSource::Embedded))
}

/// Explicitly sync a remote signed catalog (fetching `<url>` and `<url>.sig`),
/// enforcing signature verification, schema validation, version monotonicity, and size limits.
///
/// On any failure (offline, bad signature, schema error, oversized payload, version rollback),
/// the previously verified snapshot remains untouched and `fallback_reason` explains why.
pub(crate) async fn sync_catalog_from_url(
    catalog_url: &str,
    embedded_json: &[u8],
    embedded_sig: &str,
    public_key: &[u8; 32],
    cache: &CatalogCachePaths,
) -> Result<TemplateSyncResult, PlatformError> {
    let (current, current_source) =
        load_verified_catalog(embedded_json, embedded_sig, public_key, Some(cache))?;
    let current_etag = cache.read_etag();

    if let Err(reason) = validate_sync_url(catalog_url) {
        return Ok(TemplateSyncResult {
            synced: false,
            source: current_source,
            catalog_version: current.catalog_version,
            etag: current_etag,
            fallback_reason: Some(reason),
        });
    }

    let Ok(client) = reqwest::Client::builder()
        .timeout(SYNC_TIMEOUT)
        .connect_timeout(SYNC_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        return Ok(TemplateSyncResult {
            synced: false,
            source: current_source,
            catalog_version: current.catalog_version,
            etag: current_etag,
            fallback_reason: Some("http_client_unavailable".to_owned()),
        });
    };

    let mut request = client.get(catalog_url);
    if let Some(etag) = &current_etag {
        request = request.header(IF_NONE_MATCH, etag);
    }

    let Ok(response) = request.send().await else {
        return Ok(TemplateSyncResult {
            synced: false,
            source: current_source,
            catalog_version: current.catalog_version,
            etag: current_etag,
            fallback_reason: Some("network_unavailable".to_owned()),
        });
    };

    if response.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(TemplateSyncResult {
            synced: true,
            source: current_source,
            catalog_version: current.catalog_version,
            etag: current_etag,
            fallback_reason: None,
        });
    }
    if !response.status().is_success() {
        return Ok(TemplateSyncResult {
            synced: false,
            source: current_source,
            catalog_version: current.catalog_version,
            etag: current_etag,
            fallback_reason: Some(format!("http_status_{}", response.status().as_u16())),
        });
    }

    let new_etag = response
        .headers()
        .get(ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let catalog_bytes = match read_bounded_response(response, MAX_CATALOG_BYTES).await {
        Ok(bytes) => bytes,
        Err(reason) => {
            return Ok(TemplateSyncResult {
                synced: false,
                source: current_source,
                catalog_version: current.catalog_version,
                etag: current_etag,
                fallback_reason: Some(reason),
            });
        }
    };

    let sig_url = format!("{catalog_url}.sig");
    let sig_response = match client.get(&sig_url).send().await {
        Ok(resp) if resp.status().is_success() => resp,
        _ => {
            return Ok(TemplateSyncResult {
                synced: false,
                source: current_source,
                catalog_version: current.catalog_version,
                etag: current_etag,
                fallback_reason: Some("signature_fetch_failed".to_owned()),
            });
        }
    };
    let sig_bytes = match read_bounded_response(sig_response, MAX_SIG_BYTES).await {
        Ok(bytes) => bytes,
        Err(reason) => {
            return Ok(TemplateSyncResult {
                synced: false,
                source: current_source,
                catalog_version: current.catalog_version,
                etag: current_etag,
                fallback_reason: Some(reason),
            });
        }
    };
    let Ok(sig_text) = std::str::from_utf8(&sig_bytes) else {
        return Ok(TemplateSyncResult {
            synced: false,
            source: current_source,
            catalog_version: current.catalog_version,
            etag: current_etag,
            fallback_reason: Some("signature_not_utf8".to_owned()),
        });
    };

    if verify_ed25519_base64(public_key, &catalog_bytes, sig_text).is_err() {
        return Ok(TemplateSyncResult {
            synced: false,
            source: current_source,
            catalog_version: current.catalog_version,
            etag: current_etag,
            fallback_reason: Some("signature_verification_failed".to_owned()),
        });
    }

    let Ok(candidate) = TemplateCatalog::parse_and_validate(&catalog_bytes) else {
        return Ok(TemplateSyncResult {
            synced: false,
            source: current_source,
            catalog_version: current.catalog_version,
            etag: current_etag,
            fallback_reason: Some("catalog_schema_invalid".to_owned()),
        });
    };

    if candidate.catalog_version < current.catalog_version {
        return Ok(TemplateSyncResult {
            synced: false,
            source: current_source,
            catalog_version: current.catalog_version,
            etag: current_etag,
            fallback_reason: Some("catalog_version_rollback_rejected".to_owned()),
        });
    }

    let persisted = persist_verified_catalog(
        cache,
        public_key,
        candidate.catalog_version,
        &catalog_bytes,
        sig_text.as_bytes(),
        new_etag.as_deref(),
    )?;
    if !persisted {
        let (active, active_source) =
            load_verified_catalog(embedded_json, embedded_sig, public_key, Some(cache))?;
        return Ok(TemplateSyncResult {
            synced: false,
            source: active_source,
            catalog_version: active.catalog_version,
            etag: cache.read_etag(),
            fallback_reason: Some("catalog_version_rollback_rejected".to_owned()),
        });
    }

    Ok(TemplateSyncResult {
        synced: true,
        source: CatalogSource::Synced,
        catalog_version: candidate.catalog_version,
        etag: new_etag,
        fallback_reason: None,
    })
}

fn acquire_sync_lock(cache_root: &Path) -> Result<open_compute_host::FileLock, PlatformError> {
    let lock_path = cache_root.join(".sync.lock");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|_| {
                PlatformError::new(
                    ErrorCode::ResourceUnavailable,
                    "failed to open template catalog sync lock",
                )
            })?;
        match open_compute_host::try_lock_exclusive(file) {
            Ok(Some(locked)) => return Ok(locked),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    return Err(PlatformError::new(
                        ErrorCode::ResourceUnavailable,
                        "timed out waiting for template catalog sync lock",
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                return Err(PlatformError::new(
                    ErrorCode::ResourceUnavailable,
                    "failed to lock template catalog sync",
                ));
            }
        }
    }
}

fn persist_verified_catalog(
    cache: &CatalogCachePaths,
    public_key: &[u8; 32],
    catalog_version: u64,
    catalog_bytes: &[u8],
    sig_bytes: &[u8],
    etag: Option<&str>,
) -> Result<bool, PlatformError> {
    open_compute_storage::fs::ensure_dir_secure(&cache.root_dir)?;
    open_compute_storage::fs::ensure_dir_secure(&cache.generations_dir)?;
    let _lock = acquire_sync_lock(&cache.root_dir)?;

    // Re-check the currently active generation under the exclusive lock so concurrent writers
    // cannot roll back or prune a newer snapshot.
    let active_dir_before = cache.active_generation_dir();
    if let Some(active_dir) = active_dir_before.as_ref()
        && let Ok(active_json) =
            read_bounded_file(&active_dir.join("catalog.json"), MAX_CATALOG_BYTES)
        && let Ok(active_sig_bytes) =
            read_bounded_file(&active_dir.join("catalog.json.sig"), MAX_SIG_BYTES)
        && let Ok(active_sig) = std::str::from_utf8(&active_sig_bytes)
        && verify_ed25519_base64(public_key, &active_json, active_sig).is_ok()
        && let Ok(active_catalog) = TemplateCatalog::parse_and_validate(&active_json)
        && catalog_version < active_catalog.catalog_version
    {
        return Ok(false);
    }

    let generation_name = format!("{catalog_version}-{}", uuid::Uuid::now_v7());
    let generation_dir = cache.generations_dir.join(&generation_name);
    open_compute_storage::fs::ensure_dir_secure(&generation_dir)?;

    let mut pointer_attempted = false;
    let write_result = (|| {
        open_compute_storage::fs::atomic_write(
            &generation_dir.join("catalog.json.sig"),
            sig_bytes,
        )?;
        open_compute_storage::fs::atomic_write(
            &generation_dir.join("catalog.json"),
            catalog_bytes,
        )?;
        // Only write ETag when supplied by this response so absent ETags never inherit stale values.
        if let Some(etag) = etag.map(str::trim).filter(|value| !value.is_empty()) {
            open_compute_storage::fs::atomic_write(
                &generation_dir.join("catalog.etag"),
                etag.as_bytes(),
            )?;
        }
        sync_directory(&generation_dir)?;
        sync_directory(&cache.generations_dir)?;
        // Atomically switch the single current-generation pointer after all generation files are durable.
        pointer_attempted = true;
        open_compute_storage::fs::atomic_write(&cache.current_pointer, generation_name.as_bytes())?;
        sync_directory(&cache.root_dir)?;
        Ok::<(), PlatformError>(())
    })();
    if let Err(error) = write_result {
        // Never remove a generation once pointer replacement has been attempted (dir fsync may fail post-swap).
        if !pointer_attempted {
            let _ = fs::remove_dir_all(&generation_dir);
        }
        return Err(error);
    }

    // Best-effort pruning of superseded generations under the sync lock; never remove the active generation.
    let active_name = cache
        .active_generation_dir()
        .and_then(|path| path.file_name().map(std::ffi::OsStr::to_os_string));
    if let Ok(entries) = fs::read_dir(&cache.generations_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_str() == Some(generation_name.as_str())
                || active_name.as_ref() == Some(&name)
            {
                continue;
            }
            if let Ok(meta) = fs::symlink_metadata(entry.path())
                && meta.is_dir()
                && !open_compute_host::is_reparse_point(&meta)
            {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
    Ok(true)
}

fn valid_generation_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn sync_directory(path: &Path) -> Result<(), PlatformError> {
    #[cfg(unix)]
    {
        fs::File::open(path)
            .and_then(|file| file.sync_all())
            .map_err(|_| {
                PlatformError::new(
                    ErrorCode::ResourceUnavailable,
                    "failed to fsync template catalog directory",
                )
            })
    }
    #[cfg(windows)]
    {
        open_compute_host::sync_dir(path).map_err(|_| {
            PlatformError::new(
                ErrorCode::ResourceUnavailable,
                "failed to fsync template catalog directory",
            )
        })
    }
}

fn validate_sync_url(raw: &str) -> Result<(), String> {
    let parsed = url::Url::parse(raw).map_err(|_| "invalid_catalog_url".to_owned())?;
    let allowed_scheme = parsed.scheme() == "https"
        || (parsed.scheme() == "http"
            && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")));
    if !allowed_scheme || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("invalid_catalog_url".to_owned());
    }
    Ok(())
}

async fn read_bounded_response(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut buffer = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "response_read_failed".to_owned())?
    {
        if buffer.len().saturating_add(chunk.len()) > max_bytes {
            return Err("catalog_size_limit_exceeded".to_owned());
        }
        buffer.extend_from_slice(&chunk);
    }
    Ok(buffer)
}

fn read_bounded_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>, PlatformError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|_| PlatformError::new(ErrorCode::ResourceNotFound, "cached catalog is absent"))?;
    if !meta.is_file()
        || open_compute_host::is_reparse_point(&meta)
        || meta.len() > max_bytes as u64
    {
        return Err(PlatformError::new(
            ErrorCode::ArtifactIntegrityError,
            "cached catalog exceeds size bounds",
        ));
    }
    fs::read(path).map_err(|_| {
        PlatformError::new(
            ErrorCode::ResourceUnavailable,
            "failed to read cached catalog",
        )
    })
}
