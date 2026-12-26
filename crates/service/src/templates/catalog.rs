//! Signed template catalog schema, validation, and capability filtering.

use open_compute_core::{ErrorCode, PlatformCapabilitiesV1, PlatformError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Maximum serialized catalog payload size (2 MiB).
pub(crate) const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;
/// Maximum number of templates accepted in a single catalog document.
pub(crate) const MAX_TEMPLATE_ENTRIES: usize = 256;

/// Signed catalog document (`share/templates/catalog.json`).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct TemplateCatalog {
    pub schema_version: u32,
    pub catalog_version: u64,
    pub generated_at: String,
    pub templates: Vec<TemplateEntry>,
}

/// Single verified starter template metadata record.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct TemplateEntry {
    pub id: String,
    pub name: String,
    pub summary_en: String,
    pub summary_zh: String,
    pub category: String,
    pub license: String,
    pub source_url: String,
    pub commit_oid: String,
    pub subdir: String,
    pub min_ocd_version: String,
    pub language: String,
    pub build_mode: String,
    pub required_capabilities: Vec<String>,
    pub bindings: Vec<TemplateBinding>,
    pub variables: Vec<TemplateVariable>,
    pub has_d1_migrations: bool,
}

/// Binding requirement declared by a template.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct TemplateBinding {
    pub name: String,
    pub kind: String,
}

/// Variable/secret declaration for a template (never stores secret values).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct TemplateVariable {
    pub name: String,
    pub kind: String,
    pub required: bool,
    pub description: String,
}

/// Source from which the active verified catalog was loaded.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSource {
    Embedded,
    Synced,
}

/// Template entry projected with live instance capability compatibility.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct TemplateEntryView {
    pub id: String,
    pub name: String,
    pub summary_en: String,
    pub summary_zh: String,
    pub category: String,
    pub license: String,
    pub source_url: String,
    pub commit_oid: String,
    pub subdir: String,
    pub min_ocd_version: String,
    pub language: String,
    pub build_mode: String,
    pub required_capabilities: Vec<String>,
    pub bindings: Vec<TemplateBinding>,
    pub variables: Vec<TemplateVariable>,
    pub has_d1_migrations: bool,
    pub compatible: bool,
    pub missing_capabilities: Vec<String>,
}

/// API / CLI response for listing templates.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct TemplateListResponse {
    pub catalog_version: u64,
    pub generated_at: String,
    pub source: CatalogSource,
    pub signature_verified: bool,
    pub templates: Vec<TemplateEntryView>,
}

/// API / CLI response for explicit template catalog sync.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct TemplateSyncResult {
    pub synced: bool,
    pub source: CatalogSource,
    pub catalog_version: u64,
    pub etag: Option<String>,
    pub fallback_reason: Option<String>,
}

/// Filter options when querying templates.
#[derive(Clone, Debug, Default)]
pub struct TemplateFilter<'a> {
    pub category: Option<&'a str>,
    pub query: Option<&'a str>,
    pub compatible_only: bool,
}

impl TemplateCatalog {
    /// Parse and strictly validate a raw JSON catalog payload.
    pub fn parse_and_validate(bytes: &[u8]) -> Result<Self, PlatformError> {
        if bytes.is_empty() || bytes.len() > MAX_CATALOG_BYTES {
            return Err(PlatformError::new(
                ErrorCode::ArtifactIntegrityError,
                "template catalog exceeds size bounds",
            ));
        }
        let catalog: Self = serde_json::from_slice(bytes).map_err(|_| {
            PlatformError::new(
                ErrorCode::ArtifactIntegrityError,
                "template catalog JSON is malformed",
            )
        })?;
        catalog.validate()?;
        Ok(catalog)
    }

    /// Validate schema version, entry uniqueness, commit OIDs, subdirs, and build modes.
    pub fn validate(&self) -> Result<(), PlatformError> {
        if self.schema_version != 1 {
            return Err(PlatformError::new(
                ErrorCode::ArtifactIntegrityError,
                "unsupported template catalog schema_version",
            ));
        }
        if self.catalog_version == 0 || self.generated_at.trim().is_empty() {
            return Err(PlatformError::new(
                ErrorCode::ArtifactIntegrityError,
                "template catalog version or timestamp is invalid",
            ));
        }
        if self.templates.is_empty() || self.templates.len() > MAX_TEMPLATE_ENTRIES {
            return Err(PlatformError::new(
                ErrorCode::ArtifactIntegrityError,
                "template catalog entry count is out of bounds",
            ));
        }
        let mut seen = BTreeSet::new();
        for entry in &self.templates {
            if !seen.insert(entry.id.as_str()) {
                return Err(PlatformError::new(
                    ErrorCode::ArtifactIntegrityError,
                    "duplicate template id in catalog",
                ));
            }
            entry.validate()?;
        }
        Ok(())
    }

    /// Find a template by exact ID.
    #[must_use]
    pub fn find(&self, id: &str) -> Option<&TemplateEntry> {
        self.templates.iter().find(|entry| entry.id == id)
    }
}

impl TemplateEntry {
    fn validate(&self) -> Result<(), PlatformError> {
        if self.id.is_empty()
            || self.id.len() > 64
            || !self
                .id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(invalid_entry("template id must be lowercase kebab-case"));
        }
        if self.name.trim().is_empty()
            || self.summary_en.trim().is_empty()
            || self.summary_zh.trim().is_empty()
            || self.license.trim().is_empty()
        {
            return Err(invalid_entry("template entry is missing required metadata"));
        }
        if !self.source_url.starts_with("https://") || self.source_url.contains('@') {
            return Err(invalid_entry(
                "template source_url must be a credential-free HTTPS URL",
            ));
        }
        if self.commit_oid.len() != 40
            || !self
                .commit_oid
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(invalid_entry(
                "template commit_oid must be a 40-char lowercase hex SHA",
            ));
        }
        if self.subdir.is_empty()
            || self.subdir.starts_with('/')
            || self.subdir.contains('\\')
            || self.subdir.split('/').any(|seg| seg == "..")
        {
            return Err(invalid_entry("template subdir is invalid"));
        }
        semver::Version::parse(&self.min_ocd_version)
            .map_err(|_| invalid_entry("template min_ocd_version must be valid SemVer"))?;
        if !matches!(
            self.build_mode.as_str(),
            "direct_upload" | "local_build" | "broker_build"
        ) {
            return Err(invalid_entry("template build_mode is invalid"));
        }
        for var in &self.variables {
            if !matches!(var.kind.as_str(), "plain_text" | "secret_text") {
                return Err(invalid_entry(
                    "template variable kind must be plain_text or secret_text",
                ));
            }
        }
        Ok(())
    }

    /// Evaluate compatibility against live platform capabilities and broker availability.
    #[must_use]
    pub fn to_view(
        &self,
        capabilities: Option<&PlatformCapabilitiesV1>,
        broker_available: bool,
    ) -> TemplateEntryView {
        let mut missing = Vec::new();
        let current_version = semver::Version::parse(env!("CARGO_PKG_VERSION")).ok();
        let min_version = semver::Version::parse(&self.min_ocd_version).ok();
        if let (Some(current), Some(min)) = (current_version, min_version)
            && current < min
        {
            missing.push(format!("ocd>={}", self.min_ocd_version));
        }
        for cap in &self.required_capabilities {
            if cap == "containers" && !broker_available {
                missing.push(cap.clone());
                continue;
            }
            if let Some(caps) = capabilities
                && !capability_supported(caps, cap)
            {
                missing.push(cap.clone());
            }
        }
        if self.build_mode == "broker_build"
            && !broker_available
            && !missing.iter().any(|item| item == "containers")
        {
            missing.push("containers".to_owned());
        }
        let compatible = missing.is_empty();
        TemplateEntryView {
            id: self.id.clone(),
            name: self.name.clone(),
            summary_en: self.summary_en.clone(),
            summary_zh: self.summary_zh.clone(),
            category: self.category.clone(),
            license: self.license.clone(),
            source_url: self.source_url.clone(),
            commit_oid: self.commit_oid.clone(),
            subdir: self.subdir.clone(),
            min_ocd_version: self.min_ocd_version.clone(),
            language: self.language.clone(),
            build_mode: self.build_mode.clone(),
            required_capabilities: self.required_capabilities.clone(),
            bindings: self.bindings.clone(),
            variables: self.variables.clone(),
            has_d1_migrations: self.has_d1_migrations,
            compatible,
            missing_capabilities: missing,
        }
    }

    /// Check whether this template matches filter criteria.
    #[must_use]
    pub fn matches(&self, filter: &TemplateFilter<'_>) -> bool {
        if let Some(category) = filter.category.filter(|value| !value.trim().is_empty())
            && !self.category.eq_ignore_ascii_case(category.trim())
        {
            return false;
        }
        if let Some(query) = filter.query.filter(|value| !value.trim().is_empty()) {
            let needle = query.trim().to_ascii_lowercase();
            let haystacks = [
                self.id.as_str(),
                self.name.as_str(),
                self.summary_en.as_str(),
                self.summary_zh.as_str(),
                self.category.as_str(),
            ];
            if !haystacks
                .iter()
                .any(|text| text.to_ascii_lowercase().contains(&needle))
            {
                return false;
            }
        }
        true
    }
}

fn capability_supported(capabilities: &PlatformCapabilitiesV1, name: &str) -> bool {
    if name == "workers" {
        return true;
    }
    capabilities.products.get(name).is_some_and(|cap| {
        matches!(
            cap.status,
            open_compute_core::CapabilityStatus::Supported
                | open_compute_core::CapabilityStatus::SupportedWithDeviation
        )
    })
}

fn invalid_entry(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::ArtifactIntegrityError, message)
}
