//! Durable Object and Cloudflare Artifacts directory checks for upgrade preflight.

use super::model::{PreflightDatabaseKind, PreflightFinding, PreflightFindingCategory};
use crate::schema_migrations;
use open_compute_core::InstanceId;
use rusqlite::Connection;
use std::path::Path;

/// Check Durable Object local storage format (`do/format.json` and `do/workerd`).
pub(super) fn check_durable_objects(
    root: &Path,
    instance_id: Option<InstanceId>,
    expected_workerd_version: Option<&str>,
    findings: &mut Vec<PreflightFinding>,
) {
    let do_root = root.join("do");
    if std::fs::symlink_metadata(&do_root).is_err() {
        return;
    }
    let Some(instance) = instance_id else {
        return;
    };
    let marker_path = do_root.join("format.json");
    let workerd_dir = do_root.join("workerd");
    if let Some(workerd_version) = expected_workerd_version {
        if crate::data_dir::inspect_durable_object_storage(
            root,
            &instance.to_string(),
            workerd_version,
        )
        .is_err()
        {
            findings.push(PreflightFinding::new(
                PreflightFindingCategory::DurableObjectFormatMismatch,
                PreflightDatabaseKind::DurableObjects,
                "do_verify",
                "Durable Object local storage format marker or directory is invalid or incompatible with this workerd release",
                "verify Durable Object storage ownership and format.json before upgrading",
            ));
        }
        return;
    }
    // Without an expected workerd version (storage-only check), verify structure & instance binding.
    let valid = crate::fs::validate_owned_dir(&do_root).is_ok()
        && crate::fs::validate_owned_dir(&workerd_dir).is_ok()
        && crate::fs::validate_owned_file(&marker_path).is_ok()
        && std::fs::read(&marker_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|value| {
                value
                    .get("schemaVersion")
                    .and_then(serde_json::Value::as_u64)
                    == Some(u64::from(
                        crate::data_dir::DURABLE_OBJECT_DATA_FORMAT_VERSION,
                    ))
                    && value.get("instanceId").and_then(serde_json::Value::as_str)
                        == Some(instance.as_str())
                    && value.get("uniqueKey").and_then(serde_json::Value::as_str)
                        == Some(crate::data_dir::DURABLE_OBJECT_UNIQUE_KEY)
            });
    if !valid {
        findings.push(PreflightFinding::new(
            PreflightFindingCategory::DurableObjectFormatMismatch,
            PreflightDatabaseKind::DurableObjects,
            "do_verify",
            "Durable Object local storage format marker or directory is invalid",
            "verify Durable Object storage ownership and format.json before upgrading",
        ));
    }
}

/// Check cataloged Cloudflare Artifacts bare Git repositories under `artifacts/git/`.
pub(super) fn check_artifact_repositories(
    root: &Path,
    control_snapshot: &Connection,
    findings: &mut Vec<PreflightFinding>,
) {
    if !schema_migrations::table_exists(control_snapshot, "artifact_repositories").unwrap_or(false)
    {
        return;
    }
    let Ok(mut stmt) = control_snapshot
        .prepare("SELECT id FROM artifact_repositories WHERE state = 'ready' ORDER BY id")
    else {
        return;
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) else {
        return;
    };
    let git_root = root.join("artifacts").join("git");
    for repo_id in rows.flatten() {
        let repo_dir = git_root.join(format!("{repo_id}.git"));
        if !repo_dir.exists() {
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::ArtifactRepositoryMissing,
                PreflightDatabaseKind::Artifacts,
                "artifacts_verify",
                "cataloged Cloudflare Artifacts Git repository directory is missing",
                "restore the missing Artifacts repository from backup before upgrading",
            );
            finding.logical_id = Some(repo_id);
            finding.affected_resources = 1;
            findings.push(finding);
            continue;
        }
        let structure_ok = crate::fs::validate_contained(root, &repo_dir).is_ok()
            && crate::fs::validate_owned_dir(&repo_dir).is_ok()
            && ["HEAD", "config", "description"]
                .iter()
                .all(|file| crate::fs::validate_owned_file(&repo_dir.join(file)).is_ok())
            && ["objects", "refs"]
                .iter()
                .all(|dir| crate::fs::validate_owned_dir(&repo_dir.join(dir)).is_ok());
        if !structure_ok {
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::ArtifactRepositoryCorrupt,
                PreflightDatabaseKind::Artifacts,
                "artifacts_verify",
                "cataloged Cloudflare Artifacts Git repository metadata is incomplete or corrupt",
                "retain the original installation and restore the repository from a verified backup",
            );
            finding.logical_id = Some(repo_id);
            finding.affected_resources = 1;
            findings.push(finding);
        }
    }
}
