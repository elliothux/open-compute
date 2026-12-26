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
#[derive(Clone, Debug)]
pub(crate) struct CatalogCachePaths {
    pub(crate) catalog_json: PathBuf,
    pub(crate) catalog_sig: PathBuf,
    pub(crate) etag_file: PathBuf,
}

impl CatalogCachePaths {
    pub(crate) fn in_dir(root: &Path) -> Self {
        let dir = root.join("templates-catalog");
        Self {
            catalog_json: dir.join("catalog.json"),
            catalog_sig: dir.join("catalog.json.sig"),
            etag_file: dir.join("catalog.etag"),
        }
    }

    pub(crate) fn read_etag(&self) -> Option<String> {
        fs::read_to_string(&self.etag_file)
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
        && let Ok(cached_json) = read_bounded_file(&paths.catalog_json, MAX_CATALOG_BYTES)
        && let Ok(cached_sig_bytes) = read_bounded_file(&paths.catalog_sig, MAX_SIG_BYTES)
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

    persist_verified_catalog(
        cache,
        &catalog_bytes,
        sig_text.as_bytes(),
        new_etag.as_deref(),
    )?;

    Ok(TemplateSyncResult {
        synced: true,
        source: CatalogSource::Synced,
        catalog_version: candidate.catalog_version,
        etag: new_etag,
        fallback_reason: None,
    })
}

fn persist_verified_catalog(
    cache: &CatalogCachePaths,
    catalog_bytes: &[u8],
    sig_bytes: &[u8],
    etag: Option<&str>,
) -> Result<(), PlatformError> {
    if let Some(parent) = cache.catalog_json.parent() {
        open_compute_storage::fs::ensure_dir_secure(parent)?;
    }
    // Write signature first, then catalog atomically so readers never see a newer catalog paired with an older signature.
    open_compute_storage::fs::atomic_write(&cache.catalog_sig, sig_bytes)?;
    open_compute_storage::fs::atomic_write(&cache.catalog_json, catalog_bytes)?;
    if let Some(etag) = etag {
        open_compute_storage::fs::atomic_write(&cache.etag_file, etag.as_bytes())?;
    }
    Ok(())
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
    if !meta.is_file() || meta.len() > max_bytes as u64 {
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
