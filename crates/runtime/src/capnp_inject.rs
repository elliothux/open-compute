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

        let prep_default_ca = inject_loopback_mtls(
            &prep_static,
            ConfigRole::PythonPreparation,
            &mtls,
            &prep_services,
            None,
        )
        .unwrap();
        assert!(!prep_default_ca.is_empty());
    }

    fn runtime_services() -> Vec<ExternalHttpsInjection> {
        vec![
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
        ]
    }

    fn prep_services() -> Vec<ExternalHttpsInjection> {
        let mut services = runtime_services();
        services.push(ExternalHttpsInjection {
            name: "do-router".into(),
            address: "127.0.0.1:10004".parse().unwrap(),
            certificate_host: DO_ROUTER_DNS_SAN.into(),
        });
        services
    }

    fn service_map(
        services: &[ExternalHttpsInjection],
    ) -> BTreeMap<String, &ExternalHttpsInjection> {
        services
            .iter()
            .map(|service| (service.name.clone(), service))
            .collect()
    }

    fn non_struct_root_message() -> Vec<u8> {
        // 1 segment, 1 word whose root pointer has kind=1 (list pointer, not struct).
        let mut bytes = Vec::with_capacity(16);
        bytes.extend_from_slice(&0_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u64.to_le_bytes());
        bytes
    }

    fn replace_unique_bytes(bytes: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
        assert_eq!(needle.len(), replacement.len());
        let matches: Vec<usize> = bytes
            .windows(needle.len())
            .enumerate()
            .filter_map(|(idx, window)| (window == needle).then_some(idx))
            .collect();
        assert_eq!(matches.len(), 1, "expected unique marker in config bytes");
        let mut out = bytes.to_vec();
        let start = matches[0];
        out[start..start + needle.len()].copy_from_slice(replacement);
        out
    }

    fn build_static_fixture_custom(socket_names: &[&str], service_names: &[&str]) -> Vec<u8> {
        let mut msg = Builder::<HeapAllocator>::new_default();
        {
            let mut root = msg.init_root::<config::Builder<'_>>();
            root.set_structured_logging(true);
            let mut sockets = root.reborrow().init_sockets(socket_names.len() as u32);
            for (i, name) in socket_names.iter().enumerate() {
                let mut socket = sockets.reborrow().get(i as u32);
                socket.set_name(*name);
                socket.set_address("127.0.0.1:0");
                let _ = socket.init_http();
            }
            let mut services = root.init_services(service_names.len() as u32);
            for (i, name) in service_names.iter().enumerate() {
                let mut svc = services.reborrow().get(i as u32);
                svc.set_name(*name);
                if *name == "ingress" {
                    let _ = svc.init_disk();
                } else {
                    let ext = svc.init_external();
                    let _ = ext.init_http();
                }
            }
        }
        let mut out = Vec::new();
        serialize::write_message(&mut out, &msg).unwrap();
        out
    }

    struct HttpTamper<'a> {
        name: &'a str,
        address: &'a str,
        is_https: bool,
        connect_host: &'a str,
        require_client_certs: bool,
        trust_browser_cas: bool,
        trusted_ca: Option<&'a str>,
        duplicate_http: bool,
        extra_socket: Option<&'a str>,
    }

    impl<'a> HttpTamper<'a> {
        fn valid(mtls: &'a GenerationMtls) -> Self {
            Self {
                name: "http",
                address: "127.0.0.1:0",
                is_https: true,
                connect_host: DO_ROUTER_CONNECT_HOST,
                require_client_certs: true,
                trust_browser_cas: false,
                trusted_ca: Some(mtls.ingress_client_ca_pem()),
                duplicate_http: false,
                extra_socket: None,
            }
        }
    }

    struct SvcTamper<'a> {
        is_external: bool,
        address: &'a str,
        is_https: bool,
        certificate_host: &'a str,
        do_router_connect_host: &'a str,
        trust_browser_cas: bool,
        trusted_ca: Option<&'a str>,
    }

    struct SvcListTamper<'a> {
        override_svc: Option<(&'a str, SvcTamper<'a>)>,
        extra_service_name: Option<&'a str>,
        omit_service_name: Option<&'a str>,
    }

    impl<'a> SvcListTamper<'a> {
        fn none() -> Self {
            Self {
                override_svc: None,
                extra_service_name: None,
                omit_service_name: None,
            }
        }
    }

    fn build_tampered_config(
        role: ConfigRole,
        mtls: &GenerationMtls,
        services: &[ExternalHttpsInjection],
        do_router_override: Option<&DoRouterClientMtls<'_>>,
        http: &HttpTamper<'_>,
        svc_tamper: SvcListTamper<'_>,
    ) -> Vec<u8> {
        let SvcListTamper {
            override_svc,
            extra_service_name,
            omit_service_name,
        } = svc_tamper;
        let mut msg = Builder::<HeapAllocator>::new_default();
        {
            let mut root = msg.init_root::<config::Builder<'_>>();
            root.set_structured_logging(true);
            let socket_count =
                1 + u32::from(http.duplicate_http) + u32::from(http.extra_socket.is_some());
            let mut sockets = root.reborrow().init_sockets(socket_count);
            {
                let mut socket = sockets.reborrow().get(0);
                socket.set_name(http.name);
                socket.set_address(http.address);
                if http.is_https {
                    let mut https = socket.init_https();
                    let mut options = https.reborrow().init_options();
                    if role == ConfigRole::Runtime {
                        options.set_capnp_connect_host(http.connect_host);
                    }
                    let mut tls = https.init_tls_options();
                    tls.set_require_client_certs(http.require_client_certs);
                    tls.set_trust_browser_cas(http.trust_browser_cas);
                    match http.trusted_ca {
                        Some(ca) => {
                            let mut trusted = tls.init_trusted_certificates(1);
                            trusted.set(0, ca);
                        }
                        None => {
                            let _ = tls.init_trusted_certificates(0);
                        }
                    }
                } else {
                    let _ = socket.init_http();
                }
            }
            let mut next_sock = 1_u32;
            if http.duplicate_http {
                let mut dup = sockets.reborrow().get(next_sock);
                dup.set_name("http");
                dup.set_address("127.0.0.1:0");
                let mut https = dup.init_https();
                if role == ConfigRole::Runtime {
                    https
                        .reborrow()
                        .init_options()
                        .set_capnp_connect_host(DO_ROUTER_CONNECT_HOST);
                }
                let mut tls = https.init_tls_options();
                tls.set_require_client_certs(true);
                tls.set_trust_browser_cas(false);
                tls.init_trusted_certificates(1)
                    .set(0, mtls.ingress_client_ca_pem());
                next_sock += 1;
            }
            if let Some(extra_name) = http.extra_socket {
                let mut extra = sockets.reborrow().get(next_sock);
                extra.set_name(extra_name);
                extra.set_address("127.0.0.1:0");
                let _ = extra.init_http();
            }

            let kept: Vec<&ExternalHttpsInjection> = services
                .iter()
                .filter(|spec| Some(spec.name.as_str()) != omit_service_name)
                .collect();
            let svc_count = kept.len() as u32 + u32::from(extra_service_name.is_some());
            let mut svc_list = root.init_services(svc_count);
            for (i, spec) in kept.iter().enumerate() {
                let mut svc = svc_list.reborrow().get(i as u32);
                svc.set_name(&spec.name);
                let default_ca = match (spec.name.as_str(), do_router_override) {
                    ("do-router", Some(override_mtls)) => override_mtls.server_ca_pem,
                    _ => mtls.callback_server_ca_pem(),
                };
                let (is_external, addr, is_https, cert_host, dr_connect, trust_browsers, ca) =
                    match override_svc.as_ref() {
                        Some((target, tamper)) if *target == spec.name => (
                            tamper.is_external,
                            tamper.address.to_owned(),
                            tamper.is_https,
                            tamper.certificate_host,
                            tamper.do_router_connect_host,
                            tamper.trust_browser_cas,
                            tamper.trusted_ca,
                        ),
                        _ => (
                            true,
                            spec.address.to_string(),
                            true,
                            spec.certificate_host.as_str(),
                            DO_ROUTER_CONNECT_HOST,
                            false,
                            Some(default_ca),
                        ),
                    };
                if !is_external {
                    let _ = svc.init_disk();
                    continue;
                }
                let mut external = svc.init_external();
                external.set_address(&addr);
                if !is_https {
                    let _ = external.init_http();
                    continue;
                }
                let mut https = external.init_https();
                if spec.name == "do-router" {
                    https
                        .reborrow()
                        .init_options()
                        .set_capnp_connect_host(dr_connect);
                }
                https.set_certificate_host(cert_host);
                let mut tls = https.init_tls_options();
                tls.set_trust_browser_cas(trust_browsers);
                match ca {
                    Some(ca_pem) => tls.init_trusted_certificates(1).set(0, ca_pem),
                    None => {
                        let _ = tls.init_trusted_certificates(0);
                    }
                }
            }
            if let Some(extra_name) = extra_service_name {
                let mut svc = svc_list.reborrow().get(kept.len() as u32);
                svc.set_name(extra_name);
                let _ = svc.init_disk();
            }
        }
        let mut out = Vec::new();
        serialize::write_message(&mut out, &msg).unwrap();
        out
    }

    #[test]
    fn inject_rejects_corrupt_and_invalid_fixtures() {
        let mtls = GenerationMtls::generate().unwrap();
        let services = runtime_services();
        let base_services = &[
            "ingress",
            "runtime-source",
            "binding-backend",
            "observability-backend",
        ];

        for bad in [
            Vec::new(),
            b"not-capnp".to_vec(),
            non_struct_root_message(),
            build_static_fixture_custom(&["other"], base_services),
            build_static_fixture_custom(&["http", "http"], base_services),
            build_static_fixture_custom(
                &["http"],
                &[
                    "ingress",
                    "runtime-source",
                    "runtime-source",
                    "binding-backend",
                    "observability-backend",
                ],
            ),
            build_static_fixture_custom(&["http"], &["ingress", "runtime-source"]),
        ] {
            let err = inject_loopback_mtls(&bad, ConfigRole::Runtime, &mtls, &services, None)
                .unwrap_err();
            assert_eq!(err.code(), ErrorCode::ConfigInvalid);
        }

        let bad_bytes = [0xff_u8, 0xfe, 0xfd, 0xfc, 0xfb, 0xfa, 0xf9, 0xf8];
        let bad_sock_fixture = replace_unique_bytes(
            &build_static_fixture_custom(&["http", "bad_sock"], base_services),
            b"bad_sock",
            &bad_bytes,
        );
        assert_eq!(
            inject_loopback_mtls(
                &bad_sock_fixture,
                ConfigRole::Runtime,
                &mtls,
                &services,
                None
            )
            .unwrap_err()
            .code(),
            ErrorCode::ConfigInvalid
        );

        let bad_svc_fixture = replace_unique_bytes(
            &build_static_fixture_custom(
                &["http"],
                &[
                    "bad_svcn",
                    "runtime-source",
                    "binding-backend",
                    "observability-backend",
                ],
            ),
            b"bad_svcn",
            &bad_bytes,
        );
        assert_eq!(
            inject_loopback_mtls(
                &bad_svc_fixture,
                ConfigRole::Runtime,
                &mtls,
                &services,
                None
            )
            .unwrap_err()
            .code(),
            ErrorCode::ConfigInvalid
        );
    }

    #[test]
    fn build_external_map_and_expected_dns_san_reject_invalid_specs() {
        assert_eq!(
            expected_dns_san("runtime-source").unwrap(),
            RUNTIME_SOURCE_DNS_SAN
        );
        assert_eq!(
            expected_dns_san("binding-backend").unwrap(),
            BINDING_BACKEND_DNS_SAN
        );
        assert_eq!(
            expected_dns_san("observability-backend").unwrap(),
            OBSERVABILITY_BACKEND_DNS_SAN
        );
        assert_eq!(expected_dns_san("do-router").unwrap(), DO_ROUTER_DNS_SAN);
        assert_eq!(
            expected_dns_san("unknown-service").unwrap_err().code(),
            ErrorCode::ConfigInvalid
        );

        let mut non_loopback = runtime_services();
        non_loopback[0].address = "192.0.2.1:10001".parse().unwrap();
        assert_eq!(
            build_external_map(ConfigRole::Runtime, &non_loopback)
                .unwrap_err()
                .code(),
            ErrorCode::ConfigInvalid
        );

        let mut zero_port = runtime_services();
        zero_port[0].address = "127.0.0.1:0".parse().unwrap();
        assert_eq!(
            build_external_map(ConfigRole::Runtime, &zero_port)
                .unwrap_err()
                .code(),
            ErrorCode::ConfigInvalid
        );

        let mut wrong_san = runtime_services();
        wrong_san[0].certificate_host = BINDING_BACKEND_DNS_SAN.into();
        assert_eq!(
            build_external_map(ConfigRole::Runtime, &wrong_san)
                .unwrap_err()
                .code(),
            ErrorCode::ConfigInvalid
        );

        let mut dup = runtime_services();
        dup.push(dup[0].clone());
        assert_eq!(
            build_external_map(ConfigRole::Runtime, &dup)
                .unwrap_err()
                .code(),
            ErrorCode::ConfigInvalid
        );

        let mut missing = runtime_services();
        missing.pop();
        assert_eq!(
            build_external_map(ConfigRole::Runtime, &missing)
                .unwrap_err()
                .code(),
            ErrorCode::ConfigInvalid
        );

        assert_eq!(
            build_external_map(ConfigRole::Runtime, &prep_services())
                .unwrap_err()
                .code(),
            ErrorCode::ConfigInvalid
        );
        assert_eq!(
            build_external_map(ConfigRole::PythonPreparation, &runtime_services())
                .unwrap_err()
                .code(),
            ErrorCode::ConfigInvalid
        );

        let mut unknown = runtime_services();
        unknown[0].name = "unexpected".into();
        assert_eq!(
            build_external_map(ConfigRole::Runtime, &unknown)
                .unwrap_err()
                .code(),
            ErrorCode::ConfigInvalid
        );
    }

    #[test]
    fn verify_injected_config_rejects_tampered_fields() {
        let mtls = GenerationMtls::generate().unwrap();
        let services = runtime_services();
        let map = service_map(&services);

        assert_eq!(
            verify_injected_config(b"bad", ConfigRole::Runtime, &mtls, &map, None)
                .unwrap_err()
                .code(),
            ErrorCode::ConfigInvalid
        );
        assert_eq!(
            verify_injected_config(
                &non_struct_root_message(),
                ConfigRole::Runtime,
                &mtls,
                &map,
                None
            )
            .unwrap_err()
            .code(),
            ErrorCode::ConfigInvalid
        );

        let mut extra_socket = HttpTamper::valid(&mtls);
        extra_socket.extra_socket = Some("metrics");
        let valid_with_extra = build_tampered_config(
            ConfigRole::Runtime,
            &mtls,
            &services,
            None,
            &extra_socket,
            SvcListTamper {
                extra_service_name: Some("ingress"),
                ..SvcListTamper::none()
            },
        );
        assert!(
            verify_injected_config(&valid_with_extra, ConfigRole::Runtime, &mtls, &map, None)
                .is_ok()
        );

        let base_http = || HttpTamper::valid(&mtls);
        let bad_http_cases = vec![
            HttpTamper {
                address: "127.0.0.1:9999",
                ..base_http()
            },
            HttpTamper {
                is_https: false,
                ..base_http()
            },
            HttpTamper {
                connect_host: "wrong-host",
                ..base_http()
            },
            HttpTamper {
                require_client_certs: false,
                ..base_http()
            },
            HttpTamper {
                trust_browser_cas: true,
                ..base_http()
            },
            HttpTamper {
                trusted_ca: None,
                ..base_http()
            },
            HttpTamper {
                trusted_ca: Some("wrong-ca"),
                ..base_http()
            },
            HttpTamper {
                name: "not-http",
                ..base_http()
            },
            HttpTamper {
                duplicate_http: true,
                ..base_http()
            },
        ];
        for http in bad_http_cases {
            let bytes = build_tampered_config(
                ConfigRole::Runtime,
                &mtls,
                &services,
                None,
                &http,
                SvcListTamper::none(),
            );
            assert_eq!(
                verify_injected_config(&bytes, ConfigRole::Runtime, &mtls, &map, None)
                    .unwrap_err()
                    .code(),
                ErrorCode::ConfigInvalid
            );
        }

        let valid_svc = || SvcTamper {
            is_external: true,
            address: "127.0.0.1:10001",
            is_https: true,
            certificate_host: RUNTIME_SOURCE_DNS_SAN,
            do_router_connect_host: DO_ROUTER_CONNECT_HOST,
            trust_browser_cas: false,
            trusted_ca: Some(mtls.callback_server_ca_pem()),
        };
        for svc in [
            SvcTamper {
                is_external: false,
                ..valid_svc()
            },
            SvcTamper {
                address: "127.0.0.1:19999",
                ..valid_svc()
            },
            SvcTamper {
                is_https: false,
                ..valid_svc()
            },
            SvcTamper {
                certificate_host: "wrong.local",
                ..valid_svc()
            },
            SvcTamper {
                trust_browser_cas: true,
                ..valid_svc()
            },
            SvcTamper {
                trusted_ca: None,
                ..valid_svc()
            },
            SvcTamper {
                trusted_ca: Some("wrong-ca"),
                ..valid_svc()
            },
        ] {
            let bytes = build_tampered_config(
                ConfigRole::Runtime,
                &mtls,
                &services,
                None,
                &base_http(),
                SvcListTamper {
                    override_svc: Some(("runtime-source", svc)),
                    ..SvcListTamper::none()
                },
            );
            assert_eq!(
                verify_injected_config(&bytes, ConfigRole::Runtime, &mtls, &map, None)
                    .unwrap_err()
                    .code(),
                ErrorCode::ConfigInvalid
            );
        }

        let missing_svc = build_tampered_config(
            ConfigRole::Runtime,
            &mtls,
            &services,
            None,
            &base_http(),
            SvcListTamper {
                omit_service_name: Some("observability-backend"),
                ..SvcListTamper::none()
            },
        );
        assert_eq!(
            verify_injected_config(&missing_svc, ConfigRole::Runtime, &mtls, &map, None)
                .unwrap_err()
                .code(),
            ErrorCode::ConfigInvalid
        );

        let prep = prep_services();
        let prep_map = service_map(&prep);
        let prep_client = mtls.issue_preparation_client_keypair().unwrap();
        let override_mtls = DoRouterClientMtls {
            server_ca_pem: mtls.ingress_server_ca_pem(),
            client_keypair: &prep_client,
        };
        let bad_dr_connect = build_tampered_config(
            ConfigRole::PythonPreparation,
            &mtls,
            &prep,
            Some(&override_mtls),
            &base_http(),
            SvcListTamper {
                override_svc: Some((
                    "do-router",
                    SvcTamper {
                        is_external: true,
                        address: "127.0.0.1:10004",
                        is_https: true,
                        certificate_host: DO_ROUTER_DNS_SAN,
                        do_router_connect_host: "wrong-router",
                        trust_browser_cas: false,
                        trusted_ca: Some(mtls.ingress_server_ca_pem()),
                    },
                )),
                ..SvcListTamper::none()
            },
        );
        assert_eq!(
            verify_injected_config(
                &bad_dr_connect,
                ConfigRole::PythonPreparation,
                &mtls,
                &prep_map,
                Some(&override_mtls),
            )
            .unwrap_err()
            .code(),
            ErrorCode::ConfigInvalid
        );

        let wrong_override_ca = build_tampered_config(
            ConfigRole::PythonPreparation,
            &mtls,
            &prep,
            Some(&override_mtls),
            &base_http(),
            SvcListTamper::none(),
        );
        assert_eq!(
            verify_injected_config(
                &wrong_override_ca,
                ConfigRole::PythonPreparation,
                &mtls,
                &prep_map,
                None,
            )
            .unwrap_err()
            .code(),
            ErrorCode::ConfigInvalid
        );
    }

    #[test]
    fn verify_injected_config_rejects_non_utf8_fields() {
        let mtls = GenerationMtls::generate().unwrap();
        let services = runtime_services();
        let map = service_map(&services);
        let prep = prep_services();
        let prep_map = service_map(&prep);
        let bad_bytes = [0xff_u8, 0xfe, 0xfd, 0xfc, 0xfb, 0xfa, 0xf9, 0xf8];
        let base_http = || HttpTamper::valid(&mtls);
        let base_svc = || SvcTamper {
            is_external: true,
            address: "127.0.0.1:10001",
            is_https: true,
            certificate_host: RUNTIME_SOURCE_DNS_SAN,
            do_router_connect_host: DO_ROUTER_CONNECT_HOST,
            trust_browser_cas: false,
            trusted_ca: Some(mtls.callback_server_ca_pem()),
        };

        let cases = vec![
            (
                replace_unique_bytes(
                    &build_tampered_config(
                        ConfigRole::Runtime,
                        &mtls,
                        &services,
                        None,
                        &HttpTamper {
                            extra_socket: Some("bad_sock"),
                            ..base_http()
                        },
                        SvcListTamper::none(),
                    ),
                    b"bad_sock",
                    &bad_bytes,
                ),
                ConfigRole::Runtime,
                &map,
            ),
            (
                replace_unique_bytes(
                    &build_tampered_config(
                        ConfigRole::Runtime,
                        &mtls,
                        &services,
                        None,
                        &HttpTamper {
                            address: "bad_addr",
                            ..base_http()
                        },
                        SvcListTamper::none(),
                    ),
                    b"bad_addr",
                    &bad_bytes,
                ),
                ConfigRole::Runtime,
                &map,
            ),
            (
                replace_unique_bytes(
                    &build_tampered_config(
                        ConfigRole::Runtime,
                        &mtls,
                        &services,
                        None,
                        &HttpTamper {
                            connect_host: "bad_host",
                            ..base_http()
                        },
                        SvcListTamper::none(),
                    ),
                    b"bad_host",
                    &bad_bytes,
                ),
                ConfigRole::Runtime,
                &map,
            ),
            (
                replace_unique_bytes(
                    &build_tampered_config(
                        ConfigRole::Runtime,
                        &mtls,
                        &services,
                        None,
                        &HttpTamper {
                            trusted_ca: Some("bad_htca"),
                            ..base_http()
                        },
                        SvcListTamper::none(),
                    ),
                    b"bad_htca",
                    &bad_bytes,
                ),
                ConfigRole::Runtime,
                &map,
            ),
            (
                replace_unique_bytes(
                    &build_tampered_config(
                        ConfigRole::Runtime,
                        &mtls,
                        &services,
                        None,
                        &base_http(),
                        SvcListTamper {
                            extra_service_name: Some("bad_svcn"),
                            ..SvcListTamper::none()
                        },
                    ),
                    b"bad_svcn",
                    &bad_bytes,
                ),
                ConfigRole::Runtime,
                &map,
            ),
            (
                replace_unique_bytes(
                    &build_tampered_config(
                        ConfigRole::Runtime,
                        &mtls,
                        &services,
                        None,
                        &base_http(),
                        SvcListTamper {
                            override_svc: Some((
                                "runtime-source",
                                SvcTamper {
                                    address: "bad_exad",
                                    ..base_svc()
                                },
                            )),
                            ..SvcListTamper::none()
                        },
                    ),
                    b"bad_exad",
                    &bad_bytes,
                ),
                ConfigRole::Runtime,
                &map,
            ),
            (
                replace_unique_bytes(
                    &build_tampered_config(
                        ConfigRole::Runtime,
                        &mtls,
                        &services,
                        None,
                        &base_http(),
                        SvcListTamper {
                            override_svc: Some((
                                "runtime-source",
                                SvcTamper {
                                    certificate_host: "bad_cert",
                                    ..base_svc()
                                },
                            )),
                            ..SvcListTamper::none()
                        },
                    ),
                    b"bad_cert",
                    &bad_bytes,
                ),
                ConfigRole::Runtime,
                &map,
            ),
            (
                replace_unique_bytes(
                    &build_tampered_config(
                        ConfigRole::Runtime,
                        &mtls,
                        &services,
                        None,
                        &base_http(),
                        SvcListTamper {
                            override_svc: Some((
                                "runtime-source",
                                SvcTamper {
                                    trusted_ca: Some("bad_exca"),
                                    ..base_svc()
                                },
                            )),
                            ..SvcListTamper::none()
                        },
                    ),
                    b"bad_exca",
                    &bad_bytes,
                ),
                ConfigRole::Runtime,
                &map,
            ),
            (
                replace_unique_bytes(
                    &build_tampered_config(
                        ConfigRole::PythonPreparation,
                        &mtls,
                        &prep,
                        None,
                        &base_http(),
                        SvcListTamper {
                            override_svc: Some((
                                "do-router",
                                SvcTamper {
                                    is_external: true,
                                    address: "127.0.0.1:10004",
                                    is_https: true,
                                    certificate_host: DO_ROUTER_DNS_SAN,
                                    do_router_connect_host: "bad_drch",
                                    trust_browser_cas: false,
                                    trusted_ca: Some(mtls.callback_server_ca_pem()),
                                },
                            )),
                            ..SvcListTamper::none()
                        },
                    ),
                    b"bad_drch",
                    &bad_bytes,
                ),
                ConfigRole::PythonPreparation,
                &prep_map,
            ),
        ];

        for (bytes, role, expected_map) in cases {
            assert_eq!(
                verify_injected_config(&bytes, role, &mtls, expected_map, None)
                    .unwrap_err()
                    .code(),
                ErrorCode::ConfigInvalid
            );
        }
    }
}
