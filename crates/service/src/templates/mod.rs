//! P29.5 Signed Template Catalog (offline-first embedded snapshot + explicit verified sync).

pub mod catalog;
pub(crate) mod sync;
pub(crate) mod verify;

use catalog::{
    CatalogSource, TemplateCatalog, TemplateEntryView, TemplateFilter, TemplateListResponse,
    TemplateSyncResult,
};
use open_compute_core::{ErrorCode, PlatformCapabilitiesV1, PlatformError};
use std::fs;
use std::path::Path;
use sync::{CatalogCachePaths, load_verified_catalog, sync_catalog_from_url};
use verify::embedded_public_key;

/// Default remote URL for explicit `ocd templates sync`.
pub const DEFAULT_TEMPLATE_CATALOG_URL: &str =
    "https://raw.githubusercontent.com/elliothux/open-compute/main/share/templates/catalog.json";

include!(concat!(env!("OUT_DIR"), "/embedded_templates.rs"));

/// Load the currently active verified template catalog (synced cache if valid, else embedded snapshot).
pub fn load_active_catalog(
    cache_root: Option<&Path>,
) -> Result<(TemplateCatalog, CatalogSource), PlatformError> {
    let public_key = embedded_public_key()?;
    let paths = cache_root.map(CatalogCachePaths::in_dir);
    load_verified_catalog(
        EMBEDDED_CATALOG_JSON,
        EMBEDDED_CATALOG_SIG,
        &public_key,
        paths.as_ref(),
    )
}

/// List templates with optional filtering and live platform capability evaluation.
pub fn list_templates(
    cache_root: Option<&Path>,
    capabilities: Option<&PlatformCapabilitiesV1>,
    broker_available: bool,
    filter: &TemplateFilter<'_>,
) -> Result<TemplateListResponse, PlatformError> {
    let (catalog, source) = load_active_catalog(cache_root)?;
    let templates = catalog
        .templates
        .iter()
        .filter(|entry| entry.matches(filter))
        .map(|entry| entry.to_view(capabilities, broker_available))
        .filter(|view| !filter.compatible_only || view.compatible)
        .collect();
    Ok(TemplateListResponse {
        catalog_version: catalog.catalog_version,
        generated_at: catalog.generated_at,
        source,
        signature_verified: true,
        templates,
    })
}

/// Get a single verified template entry by ID.
pub fn get_template(
    cache_root: Option<&Path>,
    template_id: &str,
    capabilities: Option<&PlatformCapabilitiesV1>,
    broker_available: bool,
) -> Result<TemplateEntryView, PlatformError> {
    let (catalog, _) = load_active_catalog(cache_root)?;
    let entry = catalog
        .find(template_id)
        .ok_or_else(|| PlatformError::new(ErrorCode::ResourceNotFound, "template was not found"))?;
    Ok(entry.to_view(capabilities, broker_available))
}

/// Explicitly synchronize the template catalog from `catalog_url` (or the default release URL).
pub async fn sync_catalog(
    cache_root: &Path,
    catalog_url: Option<&str>,
) -> Result<TemplateSyncResult, PlatformError> {
    let public_key = embedded_public_key()?;
    let paths = CatalogCachePaths::in_dir(cache_root);
    let url = catalog_url.unwrap_or(DEFAULT_TEMPLATE_CATALOG_URL);
    sync_catalog_from_url(
        url,
        EMBEDDED_CATALOG_JSON,
        EMBEDDED_CATALOG_SIG,
        &public_key,
        &paths,
    )
    .await
}

/// Materialize an embedded starter template's verified source files into `target_dir` for offline deploy.
///
/// Only materializes embedded files when the active catalog entry's `(id, commit_oid)` matches
/// the embedded catalog snapshot's `(id, commit_oid)` so newer synced entries never execute stale
/// embedded source files.
pub fn materialize_embedded_template(
    template_id: &str,
    commit_oid: &str,
    target_dir: &Path,
) -> Result<bool, PlatformError> {
    let public_key = embedded_public_key()?;
    let (embedded, _) = load_verified_catalog(
        EMBEDDED_CATALOG_JSON,
        EMBEDDED_CATALOG_SIG,
        &public_key,
        None,
    )?;
    let Some(entry) = embedded.find(template_id) else {
        return Ok(false);
    };
    if !entry.commit_oid.eq_ignore_ascii_case(commit_oid) {
        return Ok(false);
    }

    let prefix = format!("{template_id}/");
    let mut written = 0_usize;
    for (relative, bytes) in EMBEDDED_TEMPLATE_FILES {
        let Some(inner) = relative.strip_prefix(&prefix) else {
            continue;
        };
        if inner.is_empty()
            || inner.starts_with('/')
            || inner.contains('\\')
            || inner.bytes().any(|b| b == 0)
            || inner
                .split('/')
                .any(|part| part.is_empty() || part == ".." || part == ".")
        {
            return Err(PlatformError::new(
                ErrorCode::ArtifactIntegrityError,
                "embedded template path is invalid",
            ));
        }
        let destination = target_dir.join(inner);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|_| {
                PlatformError::new(
                    ErrorCode::ResourceUnavailable,
                    "failed to create template workspace directory",
                )
            })?;
        }
        if let Ok(meta) = fs::symlink_metadata(&destination)
            && open_compute_host::is_reparse_point(&meta)
        {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "embedded template destination contains a symlink",
            ));
        }
        fs::write(&destination, bytes).map_err(|_| {
            PlatformError::new(
                ErrorCode::ResourceUnavailable,
                "failed to materialize embedded template file",
            )
        })?;
        written += 1;
    }
    Ok(written > 0)
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
