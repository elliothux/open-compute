//! Readiness probe against the formal system worker over Unix socket (Unix)
//! or loopback mTLS HTTPS (Windows).

use super::IngressEndpoint;
use open_compute_core::{ErrorCode, PlatformError};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::time::timeout;

/// Formal ingress probe contract.
pub const READY_PATH: &str = "/internal/ready";

const MAX_RESPONSE: usize = 8 * 1024;
const MAX_HEADER: usize = 4 * 1024;

/// Probe `/internal/ready` on a Unix socket (Unix).
#[cfg(unix)]
pub async fn probe_ready(socket: &Path, deadline: Duration) -> Result<(), PlatformError> {
    probe_path(socket, READY_PATH, deadline).await
}

/// Probe `/internal/ready` on a Unix socket (unsupported on Windows; use `probe_ready_endpoint`).
#[cfg(windows)]
pub async fn probe_ready(_socket: &Path, _deadline: Duration) -> Result<(), PlatformError> {
    Err(probe_err(
        "Windows runtime ingress requires loopback mTLS via probe_ready_endpoint",
    ))
}

/// Probe `/internal/ready` against a typed [`IngressEndpoint`].
pub async fn probe_ready_endpoint(
    endpoint: &IngressEndpoint,
    deadline: Duration,
) -> Result<(), PlatformError> {
    probe_endpoint_path(endpoint, READY_PATH, deadline).await
}

/// One private GET against a Unix socket internal path, expecting 204 with no body.
#[cfg(unix)]
pub(super) async fn probe_path(
    socket: &Path,
    path: &str,
    deadline: Duration,
) -> Result<(), PlatformError> {
    timeout(deadline, probe_unix_once(socket, path))
        .await
        .map_err(|_| probe_err("runtime readiness probe timed out"))?
}

/// One private GET against a typed [`IngressEndpoint`], expecting 204 with no body.
pub(super) async fn probe_endpoint_path(
    endpoint: &IngressEndpoint,
    path: &str,
    deadline: Duration,
) -> Result<(), PlatformError> {
    match endpoint {
        #[cfg(unix)]
        IngressEndpoint::Unix(socket) => probe_path(socket, path, deadline).await,
        IngressEndpoint::LoopbackHttps {
            addr,
            tls_client_config,
            server_name,
        } => {
            let addr = *addr;
            let cfg = tls_client_config.clone();
            let name = server_name.clone();
            timeout(deadline, probe_https_once(addr, cfg, name, path))
                .await
                .map_err(|_| probe_err("runtime readiness probe timed out"))?
        }
    }
}

#[cfg(unix)]
async fn probe_unix_once(socket: &Path, path: &str) -> Result<(), PlatformError> {
    let mut stream = UnixStream::connect(socket)
        .await
        .map_err(|_| probe_err("runtime readiness probe could not connect"))?;
    send_and_check(&mut stream, path).await
}

async fn probe_https_once(
    addr: std::net::SocketAddr,
    tls_config: std::sync::Arc<rustls::ClientConfig>,
    server_name: rustls::pki_types::ServerName<'static>,
    path: &str,
) -> Result<(), PlatformError> {
    let tcp = tokio::net::TcpStream::connect(addr)
        .await
        .map_err(|_| probe_err("runtime readiness probe could not connect"))?;
    let connector = tokio_rustls::TlsConnector::from(tls_config);
    let mut tls = connector
        .connect(server_name, tcp)
        .await
        .map_err(|_| probe_err("runtime readiness probe TLS handshake failed"))?;
    send_and_check(&mut tls, path).await
}

async fn send_and_check<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    path: &str,
) -> Result<(), PlatformError> {
    let req = format!("GET {path} HTTP/1.1\r\nHost: runtime\r\nConnection: close\r\n\r\n");
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|_| probe_err("runtime readiness probe write failed"))?;
    stream
        .flush()
        .await
        .map_err(|_| probe_err("runtime readiness probe write failed"))?;
    let parsed = read_http_response(stream, Duration::from_secs(5)).await?;
    if parsed.status == 204 {
        Ok(())
    } else {
        Err(probe_err("runtime readiness probe was rejected"))
    }
}

struct ParsedResponse {
    status: u16,
}

async fn read_http_response<S: AsyncRead + Unpin>(
    stream: &mut S,
    deadline: Duration,
) -> Result<ParsedResponse, PlatformError> {
    let deadline = Instant::now() + deadline;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 256];
    let mut empty_204_headers = false;
    loop {
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            return Err(probe_err("runtime readiness probe timed out"));
        }
        let read_budget = if empty_204_headers {
            remain.min(Duration::from_millis(250))
        } else {
            remain
        };
        let n = match timeout(read_budget, stream.read(&mut tmp)).await {
            Ok(Ok(0)) => {
                if buf.is_empty() {
                    return Err(probe_err("runtime readiness probe read failed"));
                }
                break;
            }
            Ok(Ok(n)) => n,
            Ok(Err(_)) => return Err(probe_err("runtime readiness probe read failed")),
            Err(_) if empty_204_headers => {
                return Ok(ParsedResponse { status: 204 });
            }
            Err(_) => return Err(probe_err("runtime readiness probe timed out")),
        };
        if buf.len().saturating_add(n) > MAX_RESPONSE {
            return Err(probe_err("runtime readiness probe response exceeded bound"));
        }
        buf.extend_from_slice(&tmp[..n]);
        match try_parse_http(&buf, false)? {
            Some(parsed) => return Ok(parsed),
            None if empty_204_complete(&buf)? => {
                empty_204_headers = true;
            }
            None => {}
        }
    }
    try_parse_http(&buf, true)?.ok_or_else(|| probe_err("runtime readiness probe was rejected"))
}

fn empty_204_complete(buf: &[u8]) -> Result<bool, PlatformError> {
    match try_parse_http(buf, true)? {
        Some(parsed) if parsed.status == 204 => Ok(true),
        Some(_) => Ok(false),
        None => Ok(false),
    }
}

fn try_parse_http(buf: &[u8], eof: bool) -> Result<Option<ParsedResponse>, PlatformError> {
    let Some(header_end) = find_header_end(buf) else {
        if buf.len() > MAX_HEADER {
            return Err(probe_err("runtime readiness probe response exceeded bound"));
        }
        return Ok(None);
    };
    if header_end > MAX_HEADER {
        return Err(probe_err("runtime readiness probe response exceeded bound"));
    }
    let headers = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| probe_err("runtime readiness probe was rejected"))?;
    let mut lines = headers.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| probe_err("runtime readiness probe was rejected"))?;
    let mut parts = status_line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| probe_err("runtime readiness probe was rejected"))?;
    if !version.starts_with("HTTP/1.") {
        return Err(probe_err("runtime readiness probe was rejected"));
    }
    let status = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| probe_err("runtime readiness probe was rejected"))?;
    let mut content_length: Option<usize> = None;
    let mut transfer_encoding = false;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(probe_err("runtime readiness probe was rejected"));
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            transfer_encoding = true;
        }
        if name.eq_ignore_ascii_case("content-length") {
            let parsed: usize = value
                .parse()
                .map_err(|_| probe_err("runtime readiness probe was rejected"))?;
            if let Some(existing) = content_length
                && existing != parsed
            {
                return Err(probe_err("runtime readiness probe was rejected"));
            }
            content_length = Some(parsed);
        }
    }
    if transfer_encoding {
        return Err(probe_err("runtime readiness probe was rejected"));
    }
    let body_start = header_end + 4;
    if status == 204 {
        if content_length.is_some_and(|n| n != 0) {
            return Err(probe_err("runtime readiness probe was rejected"));
        }
        if buf.len() > body_start {
            return Err(probe_err("runtime readiness probe was rejected"));
        }
        if !eof {
            return Ok(None);
        }
        return Ok(Some(ParsedResponse { status }));
    }
    let content_length = content_length.unwrap_or(0);
    if content_length > MAX_RESPONSE {
        return Err(probe_err("runtime readiness probe response exceeded bound"));
    }
    if buf.len() < body_start.saturating_add(content_length) {
        if buf.len() > MAX_RESPONSE {
            return Err(probe_err("runtime readiness probe response exceeded bound"));
        }
        return Ok(None);
    }
    Ok(Some(ParsedResponse { status }))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn probe_err(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::RuntimeExitedBeforeReady, message)
}

#[cfg(test)]
fn parse_http_response_for_test(buf: &[u8]) -> Result<Option<u16>, PlatformError> {
    Ok(try_parse_http(buf, true)?.map(|p| p.status))
}

#[cfg(all(test, unix))]
#[path = "probe_tests.rs"]
mod tests;

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use crate::mtls::GenerationMtls;
    use tokio::net::TcpListener;

    #[test]
    fn http_parser_accepts_204_and_rejects_malformed() {
        assert_eq!(
            parse_http_response_for_test(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                .unwrap(),
            Some(204)
        );
        assert!(
            parse_http_response_for_test(b"HTTP/1.1 204 No Content\r\nContent-Length: 1\r\n\r\n")
                .is_err()
        );
        assert!(
            parse_http_response_for_test(
                b"HTTP/1.1 204 No Content\r\nTransfer-Encoding: chunked\r\n\r\n"
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn loopback_mtls_probe_ready_succeeds_and_rejects_missing_client_cert() {
        let mtls = GenerationMtls::generate().unwrap();
        let server_cfg = mtls
            .issue_callback_server_config(crate::mtls::INGRESS_DNS_SAN)
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_cfg_clone = server_cfg.clone();
        let server = tokio::spawn(async move {
            let acceptor = tokio_rustls::TlsAcceptor::from(server_cfg_clone);
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = tls.read(&mut buf).await.unwrap();
            tls.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let _ = tls.shutdown().await;
        });

        let client_cfg = {
            let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
            let mut roots = rustls::RootCertStore::empty();
            for cert in rustls::pki_types::CertificateDer::pem_slice_iter(
                mtls.callback_server_ca_pem().as_bytes(),
            ) {
                roots.add(cert.unwrap()).unwrap();
            }
            let certs = rustls::pki_types::CertificateDer::pem_slice_iter(
                mtls.callback_client_keypair()
                    .certificate_chain_pem()
                    .as_bytes(),
            )
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
            let key = rustls::pki_types::PrivateKeyDer::from_pem_slice(
                mtls.callback_client_keypair().private_key_pem().as_bytes(),
            )
            .unwrap();
            std::sync::Arc::new(
                rustls::ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .unwrap()
                    .with_root_certificates(roots)
                    .with_client_auth_cert(certs, key)
                    .unwrap(),
            )
        };
        use rustls::pki_types::pem::PemObject;
        let endpoint = IngressEndpoint::LoopbackHttps {
            addr,
            tls_client_config: client_cfg,
            server_name: GenerationMtls::ingress_server_name().unwrap(),
        };
        probe_ready_endpoint(&endpoint, Duration::from_secs(5))
            .await
            .unwrap();
        server.await.unwrap();

        // Plaintext Unix probe API rejects on Windows.
        assert!(
            probe_ready(Path::new(r"C:\missing.sock"), Duration::from_secs(1))
                .await
                .is_err()
        );
    }
}
