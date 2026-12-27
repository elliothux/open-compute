//! P29.3 External Git Webhook intake (GitHub, GitLab, Gitea, Forgejo).
//!
//! Enforces cryptographic HMAC/token authentication, `(provider, delivery_id)` deduplication,
//! branch-delete preview teardown, and **zero production secrets on external PRs**.

use axum::http::HeaderMap;
use hmac::{Hmac, Mac};
use open_compute_core::{ErrorCode, PlatformError};
use open_compute_storage::deploy_builds::{WebhookProvider, sha256_hex};
use sha2::Sha256;
use subtle::ConstantTimeEq as _;

type HmacSha256 = Hmac<Sha256>;

/// Normalized Git webhook action extracted from a verified provider payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebhookEventAction {
    /// Push to a branch (may be production branch or preview branch).
    Push { branch: String, commit_oid: String },
    /// Branch deleted -> cancel in-flight builds and tear down preview route.
    BranchDelete { branch: String },
    /// Pull request / merge request opened or synchronized.
    PullRequest {
        branch: String,
        commit_oid: String,
        is_external_pr: bool,
    },
    /// Pull request closed -> tear down preview route.
    PullRequestClosed { branch: String },
    /// Valid event that requires no build action (e.g. ping, tag, issue comment).
    Ignored,
}

/// Verified webhook delivery metadata and normalized event action.
#[derive(Clone, Debug)]
pub struct VerifiedWebhookDelivery {
    pub provider: WebhookProvider,
    pub delivery_id: String,
    pub action: WebhookEventAction,
}

/// Parse provider path segment (`github | gitlab | gitea | forgejo`).
pub fn parse_provider(raw: &str) -> Result<WebhookProvider, PlatformError> {
    match raw.to_ascii_lowercase().as_str() {
        "github" => Ok(WebhookProvider::Github),
        "gitlab" => Ok(WebhookProvider::Gitlab),
        "gitea" => Ok(WebhookProvider::Gitea),
        "forgejo" => Ok(WebhookProvider::Forgejo),
        _ => Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "unsupported webhook provider",
        )),
    }
}

/// Verify provider signature/token against the connection's secret or digest,
/// extract the unique `delivery_id`, and parse the normalized event action.
///
/// Note: For GitHub/Gitea/Forgejo we verify `HMAC-SHA256(secret, body)` when `plaintext_secret`
/// is supplied, OR verify the connection's `X-Open-Compute-Webhook-Token` / `X-Gitlab-Token`
/// SHA-256 digest in constant time against `stored_secret_sha256`.
pub fn verify_and_parse_webhook(
    provider: WebhookProvider,
    headers: &HeaderMap,
    body: &[u8],
    stored_secret_sha256: Option<&str>,
    hmac_key: Option<&[u8]>,
) -> Result<VerifiedWebhookDelivery, PlatformError> {
    verify_signature(provider, headers, body, stored_secret_sha256, hmac_key)?;
    let delivery_id = extract_delivery_id(provider, headers, body)?;
    let payload: serde_json::Value = serde_json::from_slice(body).map_err(|_| {
        PlatformError::new(ErrorCode::ConfigInvalid, "webhook JSON body is malformed")
    })?;
    let action = parse_event_action(provider, headers, &payload)?;
    Ok(VerifiedWebhookDelivery {
        provider,
        delivery_id,
        action,
    })
}

/// Compute `sha256=<hex>` HMAC signature (useful for both verification and tests).
pub fn compute_hmac_sha256_hex(secret: &[u8], body: &[u8]) -> Result<String, PlatformError> {
    let mut mac = HmacSha256::new_from_slice(secret).map_err(|_| {
        PlatformError::new(
            ErrorCode::PlatformUnavailable,
            "HMAC key initialization failed",
        )
    })?;
    mac.update(body);
    Ok(hex::encode(mac.finalize().into_bytes()))
}

fn verify_signature(
    provider: WebhookProvider,
    headers: &HeaderMap,
    body: &[u8],
    stored_secret_sha256: Option<&str>,
    hmac_key: Option<&[u8]>,
) -> Result<(), PlatformError> {
    match provider {
        WebhookProvider::Gitlab => {
            let token = header_str(headers, "x-gitlab-token").ok_or_else(auth_failed)?;
            let expected_hash = stored_secret_sha256.ok_or_else(auth_failed)?;
            let provided_hash = sha256_hex(token.as_bytes());
            if !ct_eq_str(&provided_hash, expected_hash) {
                return Err(auth_failed());
            }
            Ok(())
        }
        WebhookProvider::Github | WebhookProvider::Gitea | WebhookProvider::Forgejo => {
            let sig_header = match provider {
                WebhookProvider::Github => "x-hub-signature-256",
                WebhookProvider::Gitea => "x-gitea-signature",
                WebhookProvider::Forgejo => "x-forgejo-signature",
                WebhookProvider::Gitlab => unreachable!(),
            };
            let provided_sig = header_str(headers, sig_header).ok_or_else(auth_failed)?;
            let provided_hex = provided_sig
                .strip_prefix("sha256=")
                .unwrap_or(provided_sig)
                .trim();
            if provided_hex.len() != 64 {
                return Err(auth_failed());
            }
            // Fail closed: GitHub/Gitea/Forgejo HMAC verification requires the plaintext secret key.
            // Never fall back to the stored SHA-256 hex digest string as an HMAC key.
            let Some(key_bytes) = hmac_key.filter(|key| !key.is_empty()) else {
                return Err(auth_failed());
            };
            let expected_hex = compute_hmac_sha256_hex(key_bytes, body)?;
            if !ct_eq_str(&provided_hex.to_ascii_lowercase(), &expected_hex) {
                return Err(auth_failed());
            }
            Ok(())
        }
    }
}

fn extract_delivery_id(
    provider: WebhookProvider,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<String, PlatformError> {
    let header_name = match provider {
        WebhookProvider::Github => "x-github-delivery",
        WebhookProvider::Gitlab => "x-gitlab-event-uuid",
        WebhookProvider::Gitea => "x-gitea-delivery",
        WebhookProvider::Forgejo => "x-forgejo-delivery",
    };
    let id = header_str(headers, header_name)
        .filter(|value| !value.trim().is_empty() && value.len() <= 128)
        .map_or_else(|| format!("sha256:{}", sha256_hex(body)), str::to_owned);
    Ok(id)
}

fn parse_event_action(
    provider: WebhookProvider,
    headers: &HeaderMap,
    payload: &serde_json::Value,
) -> Result<WebhookEventAction, PlatformError> {
    match provider {
        WebhookProvider::Gitlab => parse_gitlab_event(headers, payload),
        WebhookProvider::Github | WebhookProvider::Gitea | WebhookProvider::Forgejo => {
            parse_github_compatible_event(provider, headers, payload)
        }
    }
}

fn parse_github_compatible_event(
    provider: WebhookProvider,
    headers: &HeaderMap,
    payload: &serde_json::Value,
) -> Result<WebhookEventAction, PlatformError> {
    let event_header = match provider {
        WebhookProvider::Github => "x-github-event",
        WebhookProvider::Gitea => "x-gitea-event",
        WebhookProvider::Forgejo => "x-forgejo-event",
        WebhookProvider::Gitlab => unreachable!(),
    };
    let event = header_str(headers, event_header).unwrap_or("push");
    match event {
        "ping" => Ok(WebhookEventAction::Ignored),
        "push" => {
            let git_ref = payload
                .get("ref")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let Some(branch) = git_ref.strip_prefix("refs/heads/") else {
                return Ok(WebhookEventAction::Ignored);
            };
            let deleted = payload
                .get("deleted")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let after = payload
                .get("after")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if deleted || is_zero_oid(after) {
                return Ok(WebhookEventAction::BranchDelete {
                    branch: branch.to_owned(),
                });
            }
            if !is_valid_oid(after) {
                return Err(PlatformError::new(
                    ErrorCode::ConfigInvalid,
                    "push webhook missing valid commit OID",
                ));
            }
            Ok(WebhookEventAction::Push {
                branch: branch.to_owned(),
                commit_oid: after.to_ascii_lowercase(),
            })
        }
        "delete" => {
            let ref_type = payload
                .get("ref_type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let branch = payload
                .get("ref")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if ref_type == "branch" && !branch.is_empty() {
                Ok(WebhookEventAction::BranchDelete {
                    branch: branch.to_owned(),
                })
            } else {
                Ok(WebhookEventAction::Ignored)
            }
        }
        "pull_request" => {
            let pr_action = payload
                .get("action")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let head_ref = payload
                .pointer("/pull_request/head/ref")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let head_sha = payload
                .pointer("/pull_request/head/sha")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if pr_action == "closed" && !head_ref.is_empty() {
                return Ok(WebhookEventAction::PullRequestClosed {
                    branch: head_ref.to_owned(),
                });
            }
            if !matches!(pr_action, "opened" | "synchronize" | "reopened") {
                return Ok(WebhookEventAction::Ignored);
            }
            if head_ref.is_empty() || !is_valid_oid(head_sha) {
                return Err(PlatformError::new(
                    ErrorCode::ConfigInvalid,
                    "pull_request webhook missing head ref or sha",
                ));
            }
            // External fork PR detection: head repo full_name/id differs from base repo OR head repo is null/fork.
            let head_repo_name = payload
                .pointer("/pull_request/head/repo/full_name")
                .and_then(serde_json::Value::as_str);
            let base_repo_name = payload
                .pointer("/pull_request/base/repo/full_name")
                .and_then(serde_json::Value::as_str);
            let head_is_fork = payload
                .pointer("/pull_request/head/repo/fork")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let is_external_pr = match (head_repo_name, base_repo_name) {
                (Some(h), Some(b)) => h != b || head_is_fork,
                _ => true, // Fail closed: treat unknown head/base as external PR (zero prod secrets!).
            };
            Ok(WebhookEventAction::PullRequest {
                branch: head_ref.to_owned(),
                commit_oid: head_sha.to_ascii_lowercase(),
                is_external_pr,
            })
        }
        _ => Ok(WebhookEventAction::Ignored),
    }
}

fn parse_gitlab_event(
    headers: &HeaderMap,
    payload: &serde_json::Value,
) -> Result<WebhookEventAction, PlatformError> {
    let event = header_str(headers, "x-gitlab-event").unwrap_or("Push Hook");
    match event {
        "Push Hook" => {
            let git_ref = payload
                .get("ref")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let Some(branch) = git_ref.strip_prefix("refs/heads/") else {
                return Ok(WebhookEventAction::Ignored);
            };
            let after = payload
                .get("after")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if is_zero_oid(after) {
                return Ok(WebhookEventAction::BranchDelete {
                    branch: branch.to_owned(),
                });
            }
            if !is_valid_oid(after) {
                return Err(PlatformError::new(
                    ErrorCode::ConfigInvalid,
                    "GitLab push webhook missing valid commit OID",
                ));
            }
            Ok(WebhookEventAction::Push {
                branch: branch.to_owned(),
                commit_oid: after.to_ascii_lowercase(),
            })
        }
        "Merge Request Hook" => {
            let action = payload
                .pointer("/object_attributes/action")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let branch = payload
                .pointer("/object_attributes/source_branch")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let sha = payload
                .pointer("/object_attributes/last_commit/id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if matches!(action, "close" | "merge") && !branch.is_empty() {
                return Ok(WebhookEventAction::PullRequestClosed {
                    branch: branch.to_owned(),
                });
            }
            if !matches!(action, "open" | "update" | "reopen") {
                return Ok(WebhookEventAction::Ignored);
            }
            if branch.is_empty() || !is_valid_oid(sha) {
                return Err(PlatformError::new(
                    ErrorCode::ConfigInvalid,
                    "GitLab MR webhook missing source_branch or commit sha",
                ));
            }
            let src_id = payload
                .pointer("/object_attributes/source_project_id")
                .and_then(serde_json::Value::as_i64);
            let dst_id = payload
                .pointer("/object_attributes/target_project_id")
                .and_then(serde_json::Value::as_i64);
            let is_external_pr = match (src_id, dst_id) {
                (Some(s), Some(d)) => s != d,
                _ => true,
            };
            Ok(WebhookEventAction::PullRequest {
                branch: branch.to_owned(),
                commit_oid: sha.to_ascii_lowercase(),
                is_external_pr,
            })
        }
        _ => Ok(WebhookEventAction::Ignored),
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn ct_eq_str(a: &str, b: &str) -> bool {
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

fn is_zero_oid(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b == b'0')
}

fn is_valid_oid(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit()) && !is_zero_oid(value)
}

fn auth_failed() -> PlatformError {
    PlatformError::new(
        ErrorCode::AdminAuthRequired,
        "webhook signature verification failed",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn github_hmac_verification_and_external_pr_detection() {
        let secret = b"whsec_test_secret";
        let body = serde_json::json!({
            "action": "opened",
            "pull_request": {
                "head": {
                    "ref": "contrib-fix",
                    "sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "repo": { "full_name": "contributor/repo", "fork": true }
                },
                "base": {
                    "repo": { "full_name": "org/repo", "fork": false }
                }
            }
        });
        let raw = serde_json::to_vec(&body).unwrap();
        let sig = format!("sha256={}", compute_hmac_sha256_hex(secret, &raw).unwrap());

        let mut headers = HeaderMap::new();
        headers.insert("x-github-event", HeaderValue::from_static("pull_request"));
        headers.insert("x-github-delivery", HeaderValue::from_static("deliv-1"));
        headers.insert("x-hub-signature-256", HeaderValue::from_str(&sig).unwrap());

        let parsed =
            verify_and_parse_webhook(WebhookProvider::Github, &headers, &raw, None, Some(secret))
                .unwrap();
        assert_eq!(parsed.delivery_id, "deliv-1");
        assert_eq!(
            parsed.action,
            WebhookEventAction::PullRequest {
                branch: "contrib-fix".to_owned(),
                commit_oid: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
                is_external_pr: true,
            }
        );

        // Wrong secret must fail.
        assert!(
            verify_and_parse_webhook(
                WebhookProvider::Github,
                &headers,
                &raw,
                None,
                Some(b"wrong")
            )
            .is_err()
        );
        // Missing plaintext HMAC key must fail closed even when stored_secret_sha256 is supplied.
        let stored_digest = sha256_hex(secret);
        let digest_sig = format!(
            "sha256={}",
            compute_hmac_sha256_hex(stored_digest.as_bytes(), &raw).unwrap()
        );
        let mut digest_headers = headers.clone();
        digest_headers.insert(
            "x-hub-signature-256",
            HeaderValue::from_str(&digest_sig).unwrap(),
        );
        assert!(
            verify_and_parse_webhook(
                WebhookProvider::Github,
                &digest_headers,
                &raw,
                Some(&stored_digest),
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn gitlab_token_and_branch_delete_teardown_parsing() {
        let token = "gl_hook_token_123";
        let digest = sha256_hex(token.as_bytes());
        let body = serde_json::json!({
            "ref": "refs/heads/feature/preview-1",
            "after": "0000000000000000000000000000000000000000"
        });
        let raw = serde_json::to_vec(&body).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-gitlab-event", HeaderValue::from_static("Push Hook"));
        headers.insert("x-gitlab-event-uuid", HeaderValue::from_static("gl-uuid-9"));
        headers.insert("x-gitlab-token", HeaderValue::from_static(token));

        let parsed =
            verify_and_parse_webhook(WebhookProvider::Gitlab, &headers, &raw, Some(&digest), None)
                .unwrap();
        assert_eq!(parsed.delivery_id, "gl-uuid-9");
        assert_eq!(
            parsed.action,
            WebhookEventAction::BranchDelete {
                branch: "feature/preview-1".to_owned()
            }
        );
    }
}
