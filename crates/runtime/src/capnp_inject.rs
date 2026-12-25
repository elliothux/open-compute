//! Schema-typed in-memory Cap'n Proto configuration injection for loopback mTLS.
//!
//! Reads the secret-free static binary `Workerd.Config`, clones it into a mutable
//! builder, injects ephemeral loopback addresses and mTLS keypairs/CAs into the
//! `http` socket and configured external callback services, serializes the result
//! into a [`Zeroizing`] buffer, and re-decodes it to verify every injected field.

use crate::compile::ConfigRole;
use crate::mtls::{
    BINDING_BACKEND_DNS_SAN, DO_ROUTER_DNS_SAN, GenerationMtls, OBSERVABILITY_BACKEND_DNS_SAN,
    PemKeypair, RUNTIME_SOURCE_DNS_SAN,
};
use crate::workerd_capnp::config;
use capnp::message::{Builder, HeapAllocator, ReaderOptions};
use capnp::serialize;
use open_compute_core::{ErrorCode, PlatformError};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use zeroize::Zeroizing;

const DO_ROUTER_CONNECT_HOST: &str = "do-router";
const MAX_CONFIG_TRAVERSAL_WORDS: usize = 32 * 1024 * 1024;
const MAX_CONFIG_NESTING_LIMIT: i32 = 64;

/// External callback service endpoint to inject into the Cap'n Proto config.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExternalHttpsInjection {
    pub name: String,
    pub address: SocketAddr,
    pub certificate_host: String,
}

/// Optional `do-router` mTLS client override used by `ConfigRole::PythonPreparation`.
pub(crate) struct DoRouterClientMtls<'a> {
    pub server_ca_pem: &'a str,
    pub client_keypair: &'a PemKeypair,
}

/// Inject loopback mTLS settings into a secret-free static `Workerd.Config` binary.
///
/// The returned buffer contains ephemeral private keys and must be written directly
/// to child stdin in memory without persisting to disk or logging.
pub(crate) fn inject_loopback_mtls(
    static_config: &[u8],
    role: ConfigRole,
    mtls: &GenerationMtls,
    external_services: &[ExternalHttpsInjection],
    do_router_override: Option<DoRouterClientMtls<'_>>,
) -> Result<Zeroizing<Vec<u8>>, PlatformError> {
    let reader_options = ReaderOptions {
        traversal_limit_in_words: Some(MAX_CONFIG_TRAVERSAL_WORDS),
        nesting_limit: MAX_CONFIG_NESTING_LIMIT,
    };
    let reader = serialize::read_message(&mut std::io::Cursor::new(static_config), reader_options)
        .map_err(|_| inject_err("failed to parse compiled Cap'n Proto config"))?;
    let root_reader = reader
        .get_root::<config::Reader<'_>>()
        .map_err(|_| inject_err("compiled config root is not Workerd.Config"))?;

    let mut message = Builder::<HeapAllocator>::new_default();
    message
        .set_root(root_reader)
        .map_err(|_| inject_err("failed to clone compiled Cap'n Proto config"))?;

    let external_map = build_external_map(role, external_services)?;

    {
        let mut root = message
            .get_root::<config::Builder<'_>>()
            .map_err(|_| inject_err("failed to open mutable config root"))?;

        // 1. Inject `sockets[name="http"]` as loopback HTTPS with mandatory client certs.
        let mut sockets = root
            .reborrow()
            .get_sockets()
            .map_err(|_| inject_err("config sockets list is invalid"))?;
        let mut http_socket_index = None;
        for idx in 0..sockets.len() {
            let name = sockets
                .reborrow()
                .get(idx)
                .get_name()
                .map_err(|_| inject_err("socket name is invalid"))?
                .to_str()
                .map_err(|_| inject_err("socket name is not UTF-8"))?;
            if name == "http" {
                if http_socket_index.is_some() {
                    return Err(inject_err("config contains duplicate http socket"));
                }
                http_socket_index = Some(idx);
            }
        }
        let http_socket_index =
            http_socket_index.ok_or_else(|| inject_err("config is missing http socket"))?;
        {
            let mut socket = sockets.reborrow().get(http_socket_index);
            socket.set_address("127.0.0.1:0");
            let mut https = socket.init_https();
            let mut options = https.reborrow().init_options();
            if role == ConfigRole::Runtime {
                options.set_capnp_connect_host(DO_ROUTER_CONNECT_HOST);
            }
            let mut tls = https.init_tls_options();
            tls.set_require_client_certs(true);
            tls.set_trust_browser_cas(false);
            let mut kp = tls.reborrow().init_keypair();
            kp.set_private_key(mtls.ingress_server_keypair().private_key_pem());
            kp.set_certificate_chain(mtls.ingress_server_keypair().certificate_chain_pem());
            let mut trusted = tls.init_trusted_certificates(1);
            trusted.set(0, mtls.ingress_client_ca_pem());
        }

        // 2. Inject configured external callback services with loopback HTTPS + mTLS.
        let mut services = root
            .get_services()
            .map_err(|_| inject_err("config services list is invalid"))?;
        let mut seen = BTreeMap::<String, usize>::new();
        for idx in 0..services.len() {
            let name = services
                .reborrow()
                .get(idx)
                .get_name()
                .map_err(|_| inject_err("service name is invalid"))?
                .to_str()
                .map_err(|_| inject_err("service name is not UTF-8"))?;
            if external_map.contains_key(name) {
                let count = seen.entry(name.to_owned()).or_insert(0);
                *count += 1;
                if *count > 1 {
                    return Err(inject_err("config contains duplicate external service"));
                }
            }
        }
        for required in external_map.keys() {
            if seen.get(required).copied() != Some(1) {
                return Err(inject_err("config is missing required external service"));
            }
        }
        for idx in 0..services.len() {
            let name = services
                .reborrow()
                .get(idx)
                .get_name()
                .map_err(|_| inject_err("service name is invalid"))?
                .to_str()
                .map_err(|_| inject_err("service name is not UTF-8"))?
                .to_owned();
            let Some(spec) = external_map.get(&name) else {
                continue;
            };
            let service = services.reborrow().get(idx);
            let mut external = service.init_external();
            external.set_address(spec.address.to_string());
            let mut https = external.init_https();
            let mut options = https.reborrow().init_options();
            if name == "do-router" {
                options.set_capnp_connect_host(DO_ROUTER_CONNECT_HOST);
            }
            https.set_certificate_host(&spec.certificate_host);
            let mut tls = https.init_tls_options();
            tls.set_trust_browser_cas(false);
            let (client_kp, server_ca_pem) = match (name.as_str(), do_router_override.as_ref()) {
                ("do-router", Some(override_mtls)) => {
                    (override_mtls.client_keypair, override_mtls.server_ca_pem)
                }
                _ => (
                    mtls.callback_client_keypair(),
                    mtls.callback_server_ca_pem(),
                ),
            };
            let mut kp = tls.reborrow().init_keypair();
            kp.set_private_key(client_kp.private_key_pem());
            kp.set_certificate_chain(client_kp.certificate_chain_pem());
            let mut trusted = tls.init_trusted_certificates(1);
            trusted.set(0, server_ca_pem);
        }
    }

    let mut out = Zeroizing::new(Vec::new());
    serialize::write_message(&mut *out, &message)
        .map_err(|_| inject_err("failed to serialize injected Cap'n Proto config"))?;

    verify_injected_config(&out, role, mtls, &external_map, do_router_override.as_ref())?;
    Ok(out)
}

fn build_external_map(
    role: ConfigRole,
    services: &[ExternalHttpsInjection],
) -> Result<BTreeMap<String, &ExternalHttpsInjection>, PlatformError> {
    let mut map = BTreeMap::new();
    for service in services {
        if !service.address.ip().is_loopback() || service.address.port() == 0 {
            return Err(inject_err(
                "external service address must be a nonzero loopback IP:port",
            ));
        }
        let expected_san = expected_dns_san(&service.name)?;
        if service.certificate_host != expected_san {
            return Err(inject_err(
                "external service certificate host does not match its expected SAN",
            ));
        }
        if map.insert(service.name.clone(), service).is_some() {
            return Err(inject_err("duplicate external service injection"));
        }
    }
    let required: &[&str] = match role {
        ConfigRole::Runtime => &["runtime-source", "binding-backend", "observability-backend"],
        ConfigRole::PythonPreparation => &[
            "runtime-source",
            "binding-backend",
            "observability-backend",
            "do-router",
        ],
    };
    if map.len() != required.len() || required.iter().any(|name| !map.contains_key(*name)) {
        return Err(inject_err(
            "external service injection set does not match config role",
        ));
    }
    Ok(map)
}

fn expected_dns_san(service_name: &str) -> Result<&'static str, PlatformError> {
    match service_name {
        "runtime-source" => Ok(RUNTIME_SOURCE_DNS_SAN),
        "binding-backend" => Ok(BINDING_BACKEND_DNS_SAN),
        "observability-backend" => Ok(OBSERVABILITY_BACKEND_DNS_SAN),
        "do-router" => Ok(DO_ROUTER_DNS_SAN),
        _ => Err(inject_err("unexpected external service name")),
    }
}

fn verify_injected_config(
    bytes: &[u8],
    role: ConfigRole,
    mtls: &GenerationMtls,
    external_map: &BTreeMap<String, &ExternalHttpsInjection>,
    do_router_override: Option<&DoRouterClientMtls<'_>>,
) -> Result<(), PlatformError> {
    let reader_options = ReaderOptions {
        traversal_limit_in_words: Some(MAX_CONFIG_TRAVERSAL_WORDS),
        nesting_limit: MAX_CONFIG_NESTING_LIMIT,
    };
    let reader = serialize::read_message(&mut std::io::Cursor::new(bytes), reader_options)
        .map_err(|_| inject_err("injected Cap'n Proto config failed round-trip decode"))?;
    let root = reader
        .get_root::<config::Reader<'_>>()
        .map_err(|_| inject_err("injected config root is invalid"))?;

    let sockets = root
        .get_sockets()
        .map_err(|_| inject_err("injected sockets list is invalid"))?;
    let mut http_matches = 0usize;
    for socket in sockets {
        let name = socket
            .get_name()
            .map_err(|_| inject_err("injected socket name is invalid"))?
            .to_str()
            .map_err(|_| inject_err("injected socket name is not UTF-8"))?;
        if name != "http" {
            continue;
        }
        http_matches += 1;
        let addr = socket
            .get_address()
            .map_err(|_| inject_err("injected socket address is invalid"))?
            .to_str()
            .map_err(|_| inject_err("injected socket address is not UTF-8"))?;
        if addr != "127.0.0.1:0" {
            return Err(inject_err("injected http socket address mismatch"));
        }
        let crate::workerd_capnp::socket::Which::Https(https) = socket
            .which()
            .map_err(|_| inject_err("injected socket variant is invalid"))?
        else {
            return Err(inject_err("injected http socket is not https"));
        };
        let options = https
            .get_options()
            .map_err(|_| inject_err("injected http socket options are invalid"))?;
        if role == ConfigRole::Runtime {
            let connect_host = options
                .get_capnp_connect_host()
                .map_err(|_| inject_err("injected capnpConnectHost is invalid"))?
                .to_str()
                .map_err(|_| inject_err("injected capnpConnectHost is not UTF-8"))?;
            if connect_host != DO_ROUTER_CONNECT_HOST {
                return Err(inject_err("injected capnpConnectHost mismatch"));
            }
        }
        let tls = https
            .get_tls_options()
            .map_err(|_| inject_err("injected socket tlsOptions are invalid"))?;
        if !tls.get_require_client_certs() || tls.get_trust_browser_cas() {
            return Err(inject_err(
                "injected socket mTLS verification flags invalid",
            ));
        }
        let trusted = tls
            .get_trusted_certificates()
            .map_err(|_| inject_err("injected socket trustedCertificates invalid"))?;
        if trusted.len() != 1
            || trusted
                .get(0)
                .map_err(|_| inject_err("injected trusted CA invalid"))?
                .to_str()
                .map_err(|_| inject_err("injected trusted CA not UTF-8"))?
                != mtls.ingress_client_ca_pem()
        {
            return Err(inject_err("injected socket trusted CA mismatch"));
        }
    }
    if http_matches != 1 {
        return Err(inject_err(
            "injected config did not preserve unique http socket",
        ));
    }

    let services = root
        .get_services()
        .map_err(|_| inject_err("injected services list is invalid"))?;
    let mut verified_external = 0usize;
    for service in services {
        let name = service
            .get_name()
            .map_err(|_| inject_err("injected service name is invalid"))?
            .to_str()
            .map_err(|_| inject_err("injected service name is not UTF-8"))?;
        let Some(spec) = external_map.get(name) else {
            continue;
        };
        verified_external += 1;
        let crate::workerd_capnp::service::Which::External(Ok(external)) = service
            .which()
            .map_err(|_| inject_err("injected service variant is invalid"))?
        else {
            return Err(inject_err("injected callback service is not external"));
        };
        let addr = external
            .get_address()
            .map_err(|_| inject_err("injected external address is invalid"))?
            .to_str()
            .map_err(|_| inject_err("injected external address is not UTF-8"))?;
        if addr != spec.address.to_string() {
            return Err(inject_err("injected external address mismatch"));
        }
        let crate::workerd_capnp::external_server::Which::Https(https) = external
            .which()
            .map_err(|_| inject_err("injected external variant is invalid"))?
        else {
            return Err(inject_err("injected external service is not https"));
        };
        let cert_host = https
            .get_certificate_host()
            .map_err(|_| inject_err("injected certificateHost is invalid"))?
            .to_str()
            .map_err(|_| inject_err("injected certificateHost is not UTF-8"))?;
        if cert_host != spec.certificate_host {
            return Err(inject_err("injected certificateHost mismatch"));
        }
        if name == "do-router" {
            let connect_host = https
                .get_options()
                .map_err(|_| inject_err("injected do-router options invalid"))?
                .get_capnp_connect_host()
                .map_err(|_| inject_err("injected do-router capnpConnectHost invalid"))?
                .to_str()
                .map_err(|_| inject_err("injected do-router capnpConnectHost not UTF-8"))?;
            if connect_host != DO_ROUTER_CONNECT_HOST {
                return Err(inject_err("injected do-router capnpConnectHost mismatch"));
            }
        }
        let tls = https
            .get_tls_options()
            .map_err(|_| inject_err("injected external tlsOptions invalid"))?;
        if tls.get_trust_browser_cas() {
            return Err(inject_err(
                "injected external service must not trust browser CAs",
            ));
        }
        let expected_ca = match (name, do_router_override) {
            ("do-router", Some(override_mtls)) => override_mtls.server_ca_pem,
            _ => mtls.callback_server_ca_pem(),
        };
        let trusted = tls
            .get_trusted_certificates()
            .map_err(|_| inject_err("injected external trustedCertificates invalid"))?;
        if trusted.len() != 1
            || trusted
                .get(0)
                .map_err(|_| inject_err("injected external CA invalid"))?
                .to_str()
                .map_err(|_| inject_err("injected external CA not UTF-8"))?
                != expected_ca
        {
            return Err(inject_err("injected external trusted CA mismatch"));
        }
    }
    if verified_external != external_map.len() {
        return Err(inject_err(
            "injected config missing expected external services",
        ));
    }
    Ok(())
}

fn inject_err(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::ConfigInvalid, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workerd_capnp::config;

    fn build_static_fixture(role: ConfigRole) -> Vec<u8> {
        let mut msg = Builder::<HeapAllocator>::new_default();
        {
            let mut root = msg.init_root::<config::Builder<'_>>();
            root.set_structured_logging(true);
            let mut sockets = root.reborrow().init_sockets(1);
            let mut http = sockets.reborrow().get(0);
            http.set_name("http");
            http.set_address("127.0.0.1:0");
            let mut opts = http.init_http();
            if role == ConfigRole::Runtime {
                opts.set_capnp_connect_host(DO_ROUTER_CONNECT_HOST);
            }
            let names: &[&str] = match role {
                ConfigRole::Runtime => &[
                    "ingress",
                    "runtime-source",
                    "binding-backend",
                    "observability-backend",
                ],
                ConfigRole::PythonPreparation => &[
                    "ingress",
                    "do-router",
                    "runtime-source",
                    "binding-backend",
                    "observability-backend",
                ],
            };
            let mut services = root.init_services(names.len() as u32);
            for (i, name) in names.iter().enumerate() {
                let mut svc = services.reborrow().get(i as u32);
                svc.set_name(*name);
                if *name == "ingress" {
                    let _ = svc.init_disk();
                } else {
                    let ext = svc.init_external();
                    let mut opts = ext.init_http();
                    if *name == "do-router" {
                        opts.set_capnp_connect_host(DO_ROUTER_CONNECT_HOST);
                    }
                }
            }
        }
        let mut out = Vec::new();
        serialize::write_message(&mut out, &msg).unwrap();
        out
    }

    #[test]
    fn round_trips_runtime_and_preparation_configs() {
        let mtls = GenerationMtls::generate().unwrap();
        let main_static = build_static_fixture(ConfigRole::Runtime);
        let runtime_services = vec![
            ExternalHttpsInjection {
                name: "runtime-source".into(),
                address: "127.0.0.1:10001".parse().unwrap(),
                certificate_host: RUNTIME_SOURCE_DNS_SAN.into(),
            },
            ExternalHttpsInjection {
                name: "binding-backend".into(),
                address: "127.0.0.1:10002".parse().unwrap(),
                certificate_host: BINDING_BACKEND_DNS_SAN.into(),
            },
            ExternalHttpsInjection {
                name: "observability-backend".into(),
                address: "127.0.0.1:10003".parse().unwrap(),
                certificate_host: OBSERVABILITY_BACKEND_DNS_SAN.into(),
            },
        ];
        let injected = inject_loopback_mtls(
            &main_static,
            ConfigRole::Runtime,
            &mtls,
            &runtime_services,
            None,
        )
        .unwrap();
        assert!(!injected.is_empty());

        let prep_static = build_static_fixture(ConfigRole::PythonPreparation);
        let prep_client = mtls.issue_preparation_client_keypair().unwrap();
        let mut prep_services = runtime_services;
        prep_services.push(ExternalHttpsInjection {
            name: "do-router".into(),
            address: "127.0.0.1:10004".parse().unwrap(),
            certificate_host: DO_ROUTER_DNS_SAN.into(),
        });
        let prep_injected = inject_loopback_mtls(
            &prep_static,
            ConfigRole::PythonPreparation,
            &mtls,
            &prep_services,
            Some(DoRouterClientMtls {
                server_ca_pem: mtls.ingress_server_ca_pem(),
                client_keypair: &prep_client,
            }),
        )
        .unwrap();
        assert!(!prep_injected.is_empty());
    }
}
