//! Native loader prefix revocation for Script deletion and deployment cutover.

use super::*;

impl WorkerdTransport {
    /// Revoke Script or route-generation prefixes in the current workerd generation.
    pub async fn revoke_worker_loaders(
        &self,
        prefixes: &[String],
        expected_generation: Option<open_compute_core::StartupId>,
    ) -> Result<(), PlatformError> {
        if prefixes.is_empty() {
            return Ok(());
        }
        let endpoint = self.endpoint()?;
        if expected_generation.is_some_and(|expected| endpoint.startup_id != Some(expected)) {
            return Err(runtime_unavailable());
        }
        let mut evidence = None;
        let result = async {
            for batch in prefixes.chunks(128) {
                let body = serde_json::to_vec(batch).map_err(|_| runtime_unavailable())?;
                let request = hyper::Request::builder()
                    .method(Method::POST)
                    .uri("http://runtime/internal/worker-loaders/revoke")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .map_err(|_| runtime_unavailable())?;
                let response = match tokio::time::timeout(
                    RESPONSE_HEADER_TIMEOUT,
                    self.request_endpoint(&endpoint.ingress, request),
                )
                .await
                {
                    Ok(Ok(response)) => response,
                    Ok(Err(_)) => {
                        evidence = Some(RuntimeFailureEvidence::ConnectFailed);
                        return Err(runtime_unavailable());
                    }
                    Err(_) => {
                        evidence = Some(RuntimeFailureEvidence::ResponseHeaderTimeout);
                        return Err(runtime_unavailable());
                    }
                };
                if response.status() != StatusCode::NO_CONTENT {
                    evidence = Some(RuntimeFailureEvidence::MalformedInternalResponse);
                    return Err(runtime_unavailable());
                }
            }
            Ok(())
        }
        .await;
        if result.is_err() {
            // A failed or unknown result cannot prove a deployment fence. Report suspicion;
            // the supervisor confirms with a functional probe before any restart.
            let supervisor = self
                .supervisor
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(supervisor) = supervisor {
                {
                    if let Some(startup_id) = endpoint.startup_id {
                        supervisor.suspect_unhealthy(
                            startup_id,
                            evidence.unwrap_or(RuntimeFailureEvidence::ConnectFailed),
                        );
                    }
                }
            }
        }
        result?;
        if expected_generation.is_some_and(|expected| self.current_generation() != Some(expected)) {
            return Err(runtime_unavailable());
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
#[path = "worker_loader_tests.rs"]
mod tests;
