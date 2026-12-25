//! Ephemeral per-generation mutual TLS identities for loopback runtime transport.
//!
//! Each workerd generation gets four directional private CAs:
//! - `ingress_server_ca`: authenticates the runtime's HTTP/CONNECT listener.
//! - `ingress_client_ca`: authenticates `ocd` probes/dispatch and per-preparation
//!   `do-router` CONNECT clients against that listener.
//! - `callback_server_ca`: authenticates `ocd`'s loopback callback listeners.
//! - `callback_client_ca`: authenticates the runtime when calling back into `ocd`.
//!
//! Private key material is held only in memory, wrapped in [`Zeroizing`], and
//! redacted from `Debug` and `Display`.

use open_compute_core::{ErrorCode, PlatformError};
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose,
};
use rustls::RootCertStore;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::server::WebPkiClientVerifier;
use std::fmt::{Debug, Display, Formatter};
use std::sync::Arc;
use time::{Duration as TimeDuration, OffsetDateTime};
use zeroize::Zeroizing;

/// DNS SAN for the main runtime ingress listener.
pub const INGRESS_DNS_SAN: &str = "ingress.open-compute.internal";
/// DNS SAN for the `runtime-source` callback listener.
pub const RUNTIME_SOURCE_DNS_SAN: &str = "runtime-source.open-compute.internal";
/// DNS SAN for the `binding-backend` callback listener.
pub const BINDING_BACKEND_DNS_SAN: &str = "binding-backend.open-compute.internal";
/// DNS SAN for the `observability-backend` callback listener.
pub const OBSERVABILITY_BACKEND_DNS_SAN: &str = "observability-backend.open-compute.internal";
/// DNS SAN for `do-router` CONNECT calls from preparation into the main runtime.
pub const DO_ROUTER_DNS_SAN: &str = "do-router.open-compute.internal";

// `GenerationMtls` is strictly ephemeral in-memory loopback identity zeroized on
// drop (matching Unix socket peer-UID lifetime), so long-running Windows
// processes and watchdog restarts never hit a 24-hour certificate cliff.
const GENERATION_TTL_DAYS: i64 = 3650;
const PREPARATION_TTL_MINUTES: i64 = 15;

/// In-memory PEM keypair whose private key is zeroized on drop and redacted in logs.
pub struct PemKeypair {
    private_key_pem: Zeroizing<String>,
    certificate_chain_pem: String,
}

impl PemKeypair {
    /// Private key in PEM format (PKCS#8). Callers must never log or persist this.
    #[must_use]
    pub fn private_key_pem(&self) -> &str {
        self.private_key_pem.as_str()
    }

    /// Certificate chain in PEM format, starting with the leaf certificate.
    #[must_use]
    pub fn certificate_chain_pem(&self) -> &str {
        &self.certificate_chain_pem
    }
}

impl Debug for PemKeypair {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PemKeypair")
            .field("private_key_pem", &"[REDACTED]")
            .field("certificate_chain_bytes", &self.certificate_chain_pem.len())
            .finish()
    }
}

impl Display for PemKeypair {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("PemKeypair([REDACTED])")
    }
}

/// Complete ephemeral mTLS bundle for one runtime generation.
pub struct GenerationMtls {
    not_before: OffsetDateTime,
    not_after: OffsetDateTime,
    ingress_server_ca_pem: String,
    ingress_server_keypair: PemKeypair,
    ingress_client_ca_pem: String,
    ingress_client_ca_key_pem: Zeroizing<String>,
    ingress_client_keypair: PemKeypair,
    callback_server_ca_pem: String,
    callback_server_ca_key_pem: Zeroizing<String>,
    callback_client_ca_pem: String,
    callback_client_keypair: PemKeypair,
    ingress_client_config: Arc<rustls::ClientConfig>,
    callback_server_config_runtime_source: Arc<rustls::ServerConfig>,
    callback_server_config_binding_backend: Arc<rustls::ServerConfig>,
    callback_server_config_observability_backend: Arc<rustls::ServerConfig>,
}

impl Debug for GenerationMtls {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GenerationMtls")
            .field("ingress_san", &INGRESS_DNS_SAN)
            .field("do_router_san", &DO_ROUTER_DNS_SAN)
            .finish_non_exhaustive()
    }
}

impl Display for GenerationMtls {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("GenerationMtls([REDACTED])")
    }
}

impl GenerationMtls {
    /// Generate fresh directional CAs and leaf certificates for one runtime generation.
    pub fn generate() -> Result<Self, PlatformError> {
        let now = OffsetDateTime::now_utc();
        let not_before = now - TimeDuration::minutes(5);
        let not_after = now + TimeDuration::days(GENERATION_TTL_DAYS);

        let (ingress_server_ca_cert, ingress_server_ca_key) =
            generate_ca("oc-ingress-server-ca", not_before, not_after)?;
        let (ingress_client_ca_cert, ingress_client_ca_key) =
            generate_ca("oc-ingress-client-ca", not_before, not_after)?;
        let (callback_server_ca_cert, callback_server_ca_key) =
            generate_ca("oc-callback-server-ca", not_before, not_after)?;
        let (callback_client_ca_cert, callback_client_ca_key) =
            generate_ca("oc-callback-client-ca", not_before, not_after)?;

        let ingress_server_ca_issuer = Issuer::new(
            ca_params("oc-ingress-server-ca", not_before, not_after)?,
            &ingress_server_ca_key,
        );
        let ingress_client_ca_issuer = Issuer::new(
            ca_params("oc-ingress-client-ca", not_before, not_after)?,
            &ingress_client_ca_key,
        );
        let callback_server_ca_issuer = Issuer::new(
            ca_params("oc-callback-server-ca", not_before, not_after)?,
            &callback_server_ca_key,
        );
        let callback_client_ca_issuer = Issuer::new(
            ca_params("oc-callback-client-ca", not_before, not_after)?,
            &callback_client_ca_key,
        );

        let ingress_server_keypair = issue_leaf(
            &ingress_server_ca_issuer,
            "oc-ingress-server",
            &[INGRESS_DNS_SAN, DO_ROUTER_DNS_SAN],
            ExtendedKeyUsagePurpose::ServerAuth,
            not_before,
            not_after,
        )?;
        let ingress_client_keypair = issue_leaf(
            &ingress_client_ca_issuer,
            "oc-ingress-client",
            &[INGRESS_DNS_SAN],
            ExtendedKeyUsagePurpose::ClientAuth,
            not_before,
            not_after,
        )?;
        let callback_client_keypair = issue_leaf(
            &callback_client_ca_issuer,
            "oc-callback-client",
            &[RUNTIME_SOURCE_DNS_SAN],
            ExtendedKeyUsagePurpose::ClientAuth,
            not_before,
            not_after,
        )?;

        let runtime_source_server_kp = issue_leaf(
            &callback_server_ca_issuer,
            "oc-runtime-source-server",
            &[RUNTIME_SOURCE_DNS_SAN],
            ExtendedKeyUsagePurpose::ServerAuth,
            not_before,
            not_after,
        )?;
        let binding_backend_server_kp = issue_leaf(
            &callback_server_ca_issuer,
            "oc-binding-backend-server",
            &[BINDING_BACKEND_DNS_SAN],
            ExtendedKeyUsagePurpose::ServerAuth,
            not_before,
            not_after,
        )?;
        let observability_backend_server_kp = issue_leaf(
            &callback_server_ca_issuer,
            "oc-observability-backend-server",
            &[OBSERVABILITY_BACKEND_DNS_SAN],
            ExtendedKeyUsagePurpose::ServerAuth,
            not_before,
            not_after,
        )?;

        let ingress_server_ca_pem = ingress_server_ca_cert.pem();
        let ingress_client_ca_pem = ingress_client_ca_cert.pem();
        let callback_server_ca_pem = callback_server_ca_cert.pem();
        let callback_client_ca_pem = callback_client_ca_cert.pem();

        let ingress_client_config =
            build_client_config(&ingress_server_ca_pem, &ingress_client_keypair)?;
        let callback_server_config_runtime_source =
            build_server_config(&callback_client_ca_pem, &runtime_source_server_kp)?;
        let callback_server_config_binding_backend =
            build_server_config(&callback_client_ca_pem, &binding_backend_server_kp)?;
        let callback_server_config_observability_backend =
            build_server_config(&callback_client_ca_pem, &observability_backend_server_kp)?;

        Ok(Self {
            not_before,
            not_after,
            ingress_server_ca_pem,
            ingress_server_keypair,
            ingress_client_ca_pem,
            ingress_client_ca_key_pem: Zeroizing::new(ingress_client_ca_key.serialize_pem()),
            ingress_client_keypair,
            callback_server_ca_pem,
            callback_server_ca_key_pem: Zeroizing::new(callback_server_ca_key.serialize_pem()),
            callback_client_ca_pem,
            callback_client_keypair,
            ingress_client_config,
            callback_server_config_runtime_source,
            callback_server_config_binding_backend,
            callback_server_config_observability_backend,
        })
    }

    /// Server keypair presented by workerd's `http` ingress socket (HTTPS + mTLS).
    #[must_use]
    pub fn ingress_server_keypair(&self) -> &PemKeypair {
        &self.ingress_server_keypair
    }

    /// CA trusted by workerd's `http` ingress socket when verifying client certs.
    #[must_use]
    pub fn ingress_client_ca_pem(&self) -> &str {
        &self.ingress_client_ca_pem
    }

    /// CA trusted by `ocd` (and preparation `do-router` clients) for the main ingress listener.
    #[must_use]
    pub fn ingress_server_ca_pem(&self) -> &str {
        &self.ingress_server_ca_pem
    }

    /// Client keypair presented by workerd when calling `ocd` callback listeners.
    #[must_use]
    pub fn callback_client_keypair(&self) -> &PemKeypair {
        &self.callback_client_keypair
    }

    /// CA trusted by workerd when verifying `ocd` callback listener certificates.
    #[must_use]
    pub fn callback_server_ca_pem(&self) -> &str {
        &self.callback_server_ca_pem
    }

    /// CA trusted by `ocd` callback listeners when verifying workerd client certificates.
    #[must_use]
    pub fn callback_client_ca_pem(&self) -> &str {
        &self.callback_client_ca_pem
    }

    /// `rustls::ClientConfig` for `ocd` probes and dispatch into this runtime generation.
    #[must_use]
    pub fn ingress_client_config(&self) -> Arc<rustls::ClientConfig> {
        self.ingress_client_config.clone()
    }

    /// Expected TLS server name for `ocd` probes and dispatch into the runtime ingress listener.
    pub fn ingress_server_name() -> Result<ServerName<'static>, PlatformError> {
        ServerName::try_from(INGRESS_DNS_SAN)
            .map(|name| name.to_owned())
            .map_err(|_| mtls_err("invalid ingress TLS server name"))
    }

    /// `rustls::ServerConfig` requiring mTLS client certs for the `runtime-source` callback.
    #[must_use]
    pub fn callback_server_config_runtime_source(&self) -> Arc<rustls::ServerConfig> {
        self.callback_server_config_runtime_source.clone()
    }

    /// `rustls::ServerConfig` requiring mTLS client certs for the `binding-backend` callback.
    #[must_use]
    pub fn callback_server_config_binding_backend(&self) -> Arc<rustls::ServerConfig> {
        self.callback_server_config_binding_backend.clone()
    }

    /// `rustls::ServerConfig` requiring mTLS client certs for the `observability-backend` callback.
    #[must_use]
    pub fn callback_server_config_observability_backend(&self) -> Arc<rustls::ServerConfig> {
        self.callback_server_config_observability_backend.clone()
    }

    /// Issue a callback server `rustls::ServerConfig` for a custom DNS SAN signed by this
    /// generation's `callback_server_ca` and requiring client certs from `callback_client_ca`.
    pub fn issue_callback_server_config(
        &self,
        dns_san: &str,
    ) -> Result<Arc<rustls::ServerConfig>, PlatformError> {
        let ca_key = KeyPair::from_pem(self.callback_server_ca_key_pem.as_str())
            .map_err(|_| mtls_err("failed to load callback server CA key"))?;
        let issuer = Issuer::new(
            ca_params("oc-callback-server-ca", self.not_before, self.not_after)?,
            &ca_key,
        );
        let kp = issue_leaf(
            &issuer,
            "oc-callback-server",
            &[dns_san],
            ExtendedKeyUsagePurpose::ServerAuth,
            self.not_before,
            self.not_after,
        )?;
        build_server_config(&self.callback_client_ca_pem, &kp)
    }

    /// Issue a short-lived client keypair signed by this generation's `ingress_client_ca`
    /// for a one-shot Python preparation process connecting to `do-router`.
    pub fn issue_preparation_client_keypair(&self) -> Result<PemKeypair, PlatformError> {
        let now = OffsetDateTime::now_utc();
        let not_before = now - TimeDuration::minutes(1);
        let not_after = now + TimeDuration::minutes(PREPARATION_TTL_MINUTES);
        let ca_key = KeyPair::from_pem(self.ingress_client_ca_key_pem.as_str())
            .map_err(|_| mtls_err("failed to load ingress client CA key"))?;
        let issuer = Issuer::new(
            ca_params("oc-ingress-client-ca", self.not_before, self.not_after)?,
            &ca_key,
        );
        issue_leaf(
            &issuer,
            "oc-python-prepare-client",
            &[DO_ROUTER_DNS_SAN],
            ExtendedKeyUsagePurpose::ClientAuth,
            not_before,
            not_after,
        )
    }

    /// Client keypair used by `ocd` when probing or dispatching to this generation.
    #[must_use]
    pub fn ingress_client_keypair(&self) -> &PemKeypair {
        &self.ingress_client_keypair
    }
}

fn ca_params(
    common_name: &str,
    not_before: OffsetDateTime,
    not_after: OffsetDateTime,
) -> Result<CertificateParams, PlatformError> {
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, common_name);
    params.distinguished_name = dn;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.not_before = not_before;
    params.not_after = not_after;
    Ok(params)
}

fn generate_ca(
    common_name: &str,
    not_before: OffsetDateTime,
    not_after: OffsetDateTime,
) -> Result<(Certificate, KeyPair), PlatformError> {
    let key = KeyPair::generate().map_err(|_| mtls_err("failed to generate ephemeral CA key"))?;
    let params = ca_params(common_name, not_before, not_after)?;
    let cert = params
        .self_signed(&key)
        .map_err(|_| mtls_err("failed to self-sign ephemeral CA"))?;
    Ok((cert, key))
}

fn issue_leaf(
    issuer: &Issuer<'_, &KeyPair>,
    common_name: &str,
    dns_sans: &[&str],
    eku: ExtendedKeyUsagePurpose,
    not_before: OffsetDateTime,
    not_after: OffsetDateTime,
) -> Result<PemKeypair, PlatformError> {
    let sans: Vec<String> = dns_sans.iter().map(|s| (*s).to_owned()).collect();
    let mut params = CertificateParams::new(sans)
        .map_err(|_| mtls_err("invalid DNS SAN in ephemeral certificate"))?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, common_name);
    params.distinguished_name = dn;
    params.is_ca = IsCa::NoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![eku];
    params.not_before = not_before;
    params.not_after = not_after;

    let key = KeyPair::generate().map_err(|_| mtls_err("failed to generate ephemeral leaf key"))?;
    let cert = params
        .signed_by(&key, issuer)
        .map_err(|_| mtls_err("failed to sign ephemeral leaf certificate"))?;
    Ok(PemKeypair {
        private_key_pem: Zeroizing::new(key.serialize_pem()),
        certificate_chain_pem: cert.pem(),
    })
}

fn parse_certs(pem: &str) -> Result<Vec<CertificateDer<'static>>, PlatformError> {
    CertificateDer::pem_slice_iter(pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| mtls_err("failed to parse ephemeral certificate PEM"))
}

fn parse_private_key(pem: &str) -> Result<PrivateKeyDer<'static>, PlatformError> {
    PrivateKeyDer::from_pem_slice(pem.as_bytes())
        .map_err(|_| mtls_err("failed to parse ephemeral private key PEM"))
}

fn build_root_store(ca_pem: &str) -> Result<RootCertStore, PlatformError> {
    let mut roots = RootCertStore::empty();
    for cert in parse_certs(ca_pem)? {
        roots
            .add(cert)
            .map_err(|_| mtls_err("failed to add ephemeral CA to root store"))?;
    }
    Ok(roots)
}

fn build_client_config(
    server_ca_pem: &str,
    client_keypair: &PemKeypair,
) -> Result<Arc<rustls::ClientConfig>, PlatformError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let roots = build_root_store(server_ca_pem)?;
    let certs = parse_certs(client_keypair.certificate_chain_pem())?;
    let key = parse_private_key(client_keypair.private_key_pem())?;
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| mtls_err("failed to configure TLS protocol versions"))?
        .with_root_certificates(roots)
        .with_client_auth_cert(certs, key)
        .map_err(|_| mtls_err("failed to configure mTLS client certificate"))?;
    Ok(Arc::new(config))
}

fn build_server_config(
    client_ca_pem: &str,
    server_keypair: &PemKeypair,
) -> Result<Arc<rustls::ServerConfig>, PlatformError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let roots = Arc::new(build_root_store(client_ca_pem)?);
    let verifier = WebPkiClientVerifier::builder_with_provider(roots, provider.clone())
        .build()
        .map_err(|_| mtls_err("failed to build mTLS client verifier"))?;
    let certs = parse_certs(server_keypair.certificate_chain_pem())?;
    let key = parse_private_key(server_keypair.private_key_pem())?;
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| mtls_err("failed to configure TLS protocol versions"))?
        .with_client_cert_verifier(verifier)
        .with_single_cert(certs, key)
        .map_err(|_| mtls_err("failed to configure mTLS server certificate"))?;
    Ok(Arc::new(config))
}

fn mtls_err(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::RuntimeInvalid, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_and_display_redact_private_keys() {
        let mtls = GenerationMtls::generate().unwrap();
        let kp = mtls.ingress_server_keypair();
        let needle = kp.private_key_pem().lines().nth(1).unwrap();
        assert!(!format!("{kp:?}").contains(needle));
        assert!(!format!("{kp}").contains(needle));
        assert!(!format!("{mtls:?}").contains(needle));
        assert!(!format!("{mtls}").contains(needle));
    }

    #[test]
    fn generation_mtls_completes_handshake_and_issues_preparation_cert() {
        let mtls = GenerationMtls::generate().unwrap();
        let _prep = mtls.issue_preparation_client_keypair().unwrap();
        let _custom = mtls
            .issue_callback_server_config("custom.open-compute.internal")
            .unwrap();
        let server_cfg = mtls.callback_server_config_runtime_source();
        let client_cfg = build_client_config(
            mtls.callback_server_ca_pem(),
            mtls.callback_client_keypair(),
        )
        .unwrap();
        let server_name = ServerName::try_from(RUNTIME_SOURCE_DNS_SAN)
            .unwrap()
            .to_owned();
        let mut client = rustls::ClientConnection::new(client_cfg, server_name).unwrap();
        let mut server = rustls::ServerConnection::new(server_cfg).unwrap();
        let mut buf = Vec::new();
        for _ in 0..8 {
            if client.wants_write() {
                buf.clear();
                client.write_tls(&mut buf).unwrap();
                server.read_tls(&mut buf.as_slice()).unwrap();
                server.process_new_packets().unwrap();
            }
            if server.wants_write() {
                buf.clear();
                server.write_tls(&mut buf).unwrap();
                client.read_tls(&mut buf.as_slice()).unwrap();
                client.process_new_packets().unwrap();
            }
        }
        assert!(!client.is_handshaking());
        assert!(!server.is_handshaking());
    }
}
