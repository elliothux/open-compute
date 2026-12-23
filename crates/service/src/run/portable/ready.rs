//! Readiness probe and single bounded JSON `ready` event emission for `ocd portable`.

use crate::http::SharedRoutes;
use hyper::header::{ACCEPT, AUTHORIZATION, USER_AGENT};
use open_compute_core::{ErrorCode, InstanceId, PlatformError, SecretString};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::time::{Duration, Instant};
use tokio::sync::watch;

pub(super) const READY_BUDGET: Duration = Duration::from_secs(60);
const PROBE_INTERVAL: Duration = Duration::from_millis(100);
const MAX_READY_LINE_BYTES: usize = 4096;
const MAX_PROBE_BODY_BYTES: usize = 256 * 1024;
const PROBE_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReadyEvent<'a> {
    v: u32,
    event: &'static str,
    instance_id: &'a str,
    api_base_url: &'a str,
    origin: &'a str,
}

#[derive(Deserialize)]
struct Envelope<T> {
    success: bool,
    result: T,
}

#[derive(Deserialize)]
struct AccountResult {
    id: InstanceId,
}

#[derive(Deserialize)]
struct CapabilitiesResult {
    cf_version: String,
}

/// Wait until the single portable instance is registered, healthy, and passes
/// direct no-proxy account and capability probes using the deployer token.
pub(super) async fn wait_until_ready(
    routes: &SharedRoutes,
    instance_id: InstanceId,
    api_base_url: &str,
    deployer_token: &SecretString,
    shutdown_rx: &mut watch::Receiver<bool>,
    instance_failed_rx: &mut watch::Receiver<bool>,
    budget: Duration,
) -> Result<(), PlatformError> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(PROBE_REQUEST_TIMEOUT)
        .build()
        .map_err(|_| {
            PlatformError::new(
                ErrorCode::PlatformUnavailable,
                "failed to build portable readiness probe client",
            )
        })?;
    let account_url = format!("{api_base_url}/accounts/{instance_id}");
    let capabilities_url = format!("{api_base_url}/open-compute/capabilities");
    let deadline = Instant::now() + budget;

    loop {
        if *shutdown_rx.borrow() {
            return Err(PlatformError::new(
                ErrorCode::PlatformUnavailable,
                "portable instance stopped before becoming ready",
            ));
        }
        if *instance_failed_rx.borrow() {
            return Err(PlatformError::new(
                ErrorCode::RuntimeUnavailable,
                "portable instance exited before becoming ready",
            ));
        }
        if Instant::now() >= deadline {
            return Err(PlatformError::new(
                ErrorCode::RuntimeUnavailable,
                "portable instance did not become ready within 60 seconds",
            ));
        }
        if routes.is_instance_ready(&instance_id)
            && probe_account_and_capabilities(
                &client,
                &account_url,
                &capabilities_url,
                instance_id,
                deployer_token,
            )
            .await
            .is_ok()
        {
            return Ok(());
        }
        tokio::select! {
            _ = shutdown_rx.changed() => {
                return Err(PlatformError::new(
                    ErrorCode::PlatformUnavailable,
                    "portable instance stopped before becoming ready",
                ));
            }
            _ = instance_failed_rx.changed() => {
                return Err(PlatformError::new(
                    ErrorCode::RuntimeUnavailable,
                    "portable instance exited before becoming ready",
                ));
            }
            _ = tokio::time::sleep(PROBE_INTERVAL) => {}
        }
    }
}

async fn probe_account_and_capabilities(
    client: &reqwest::Client,
    account_url: &str,
    capabilities_url: &str,
    expected_id: InstanceId,
    token: &SecretString,
) -> Result<(), PlatformError> {
    let account_body = probe_get(client, account_url, token).await?;
    let account: Envelope<AccountResult> =
        serde_json::from_slice(&account_body).map_err(|_| probe_error())?;
    if !account.success || account.result.id != expected_id {
        return Err(probe_error());
    }
    let capabilities_body = probe_get(client, capabilities_url, token).await?;
    let capabilities: Envelope<CapabilitiesResult> =
        serde_json::from_slice(&capabilities_body).map_err(|_| probe_error())?;
    if !capabilities.success
        || capabilities.result.cf_version.len() > 128
        || semver::Version::parse(&capabilities.result.cf_version).is_err()
    {
        return Err(probe_error());
    }
    Ok(())
}

async fn probe_get(
    client: &reqwest::Client,
    url: &str,
    token: &SecretString,
) -> Result<Vec<u8>, PlatformError> {
    let mut response = client
        .get(url)
        .header(
            USER_AGENT,
            format!("open-compute-ocd/{}", env!("CARGO_PKG_VERSION")),
        )
        .header(ACCEPT, "application/json")
        .header(AUTHORIZATION, format!("Bearer {}", token.expose()))
        .send()
        .await
        .map_err(|_| probe_error())?;
    if !response.status().is_success() {
        return Err(probe_error());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| probe_error())? {
        if body.len().saturating_add(chunk.len()) > MAX_PROBE_BODY_BYTES {
            return Err(probe_error());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub(super) fn emit_ready(
    stdout: &mut impl Write,
    instance_id: InstanceId,
    api_base_url: &str,
    origin: &str,
) -> Result<(), PlatformError> {
    let id = instance_id.to_string();
    let payload = ReadyEvent {
        v: 1,
        event: "ready",
        instance_id: &id,
        api_base_url,
        origin,
    };
    let mut line = serde_json::to_vec(&payload)
        .map_err(|_| PlatformError::new(ErrorCode::Internal, "failed to serialize ready event"))?;
    line.push(b'\n');
    if line.len() > MAX_READY_LINE_BYTES {
        return Err(PlatformError::new(
            ErrorCode::Internal,
            "ready event exceeds 4 KiB limit",
        ));
    }
    stdout
        .write_all(&line)
        .and_then(|()| stdout.flush())
        .map_err(|_| PlatformError::new(ErrorCode::Internal, "failed to write ready event"))
}

fn probe_error() -> PlatformError {
    PlatformError::new(
        ErrorCode::PlatformUnavailable,
        "portable readiness probe failed",
    )
}
