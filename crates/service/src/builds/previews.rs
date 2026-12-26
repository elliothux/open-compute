//! P29.3 Preview Routes: deterministic non-production branch hostnames and branch-delete teardown.

use crate::http::HttpState;
use open_compute_core::{InstanceId, PlatformError, VersionId, WorkerId, wall_time_ms};
use open_compute_storage::deploy_builds::{
    BranchTeardownResult, BuildsRepository, UpsertPreviewRoute, WorkerPreviewRouteRecord,
};

/// Build a canonical DNS-safe preview hostname for `(worker_name, branch, account_public_id)`.
///
/// Format: `<branch-slug>-<worker_name>.<account>.localhost` (each DNS label <= 63 chars).
#[must_use]
pub fn preview_hostname(worker_name: &str, branch: &str, account_public_id: &str) -> String {
    let branch_slug = sanitize_dns_label(branch, 28);
    let worker_slug = sanitize_dns_label(worker_name, 30);
    let label = format!("{branch_slug}-{worker_slug}");
    let label = label.trim_matches('-');
    let label = if label.is_empty() { "preview" } else { label };
    format!("{label}.{account_public_id}.localhost")
}

/// Upsert a preview route pointing a branch hostname at a specific immutable `version_id`
/// WITHOUT touching the Worker's production active deployment pointer.
pub fn upsert_branch_preview(
    state: &HttpState,
    instance_id: InstanceId,
    worker_id: WorkerId,
    worker_name: &str,
    branch: &str,
    version_id: VersionId,
) -> Result<WorkerPreviewRouteRecord, PlatformError> {
    let hostname = preview_hostname(worker_name, branch, instance_id.as_str());
    let id = format!("prv_{}", uuid::Uuid::now_v7());
    BuildsRepository::new(state.platform_storage().db()).upsert_preview_route(UpsertPreviewRoute {
        id: &id,
        instance_id,
        worker_id,
        branch,
        hostname: &hostname,
        version_id,
        now_ms: wall_time_ms(),
    })
}

/// Tear down preview routes and cancel in-flight builds when a branch or PR is deleted/closed.
pub fn teardown_branch(
    state: &HttpState,
    instance_id: InstanceId,
    worker_id: WorkerId,
    branch: &str,
) -> Result<BranchTeardownResult, PlatformError> {
    BuildsRepository::new(state.platform_storage().db()).teardown_branch_preview(
        instance_id,
        worker_id,
        branch,
        wall_time_ms(),
    )
}

fn sanitize_dns_label(raw: &str, max_len: usize) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            out.push(lower);
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= max_len {
            break;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "branch".to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_hostname_is_dns_safe_and_distinct_from_prod() {
        let host = preview_hostname("my-api", "feat/Add_OAuth2", "acct123");
        assert_eq!(host, "feat-add-oauth2-my-api.acct123.localhost");
        assert_ne!(host, "my-api.acct123.localhost");
    }
}
