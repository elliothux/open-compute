//! Reproducible Caddyfile projection for all declared public Worker namespaces.

use open_compute_core::{DaemonGatewayConfig, ErrorCode, PlatformError, PublicGatewayConfig};
use std::net::IpAddr;
use std::path::Path;

const ACME_CA: &str = "https://acme-v02.api.letsencrypt.org/directory";

/// Render and atomically publish the two platform-owned Caddyfiles.
pub(crate) fn write_managed(
    shared: &DaemonGatewayConfig,
    domains: &[String],
    gateway_dir: &Path,
    admin_socket: &Path,
    upstream_socket: &Path,
    provider_socket: &Path,
) -> Result<(), PlatformError> {
    let (managed, entrypoint) = render(
        shared,
        domains,
        gateway_dir,
        admin_socket,
        upstream_socket,
        provider_socket,
    )?;
    open_compute_storage::fs::atomic_write(
        &gateway_dir.join("managed.caddyfile"),
        managed.as_bytes(),
    )?;
    open_compute_storage::fs::atomic_write(&gateway_dir.join("Caddyfile"), entrypoint.as_bytes())
}

/// Render the platform Caddyfile and the ordered import entrypoint.
pub(crate) fn render(
    shared: &DaemonGatewayConfig,
    domains: &[String],
    gateway_dir: &Path,
    admin_socket: &Path,
    upstream_socket: &Path,
    provider_socket: &Path,
) -> Result<(String, String), PlatformError> {
    render_with_managed_path(
        shared,
        domains,
        gateway_dir,
        &gateway_dir.join("managed.caddyfile"),
        admin_socket,
        upstream_socket,
        provider_socket,
    )
}

/// Render a candidate whose private runtime paths remain on the live gateway.
pub(crate) fn render_candidate(
    shared: &DaemonGatewayConfig,
    domains: &[String],
    gateway_dir: &Path,
    candidate_managed_path: &Path,
    admin_socket: &Path,
    upstream_socket: &Path,
    provider_socket: &Path,
) -> Result<(String, String), PlatformError> {
    render_with_managed_path(
        shared,
        domains,
        gateway_dir,
        candidate_managed_path,
        admin_socket,
        upstream_socket,
        provider_socket,
    )
}

fn render_with_managed_path(
    shared: &DaemonGatewayConfig,
    domains: &[String],
    gateway_dir: &Path,
    managed_path: &Path,
    admin_socket: &Path,
    upstream_socket: &Path,
    provider_socket: &Path,
) -> Result<(String, String), PlatformError> {
    shared.validate()?;
    let mut sorted_domains: Vec<&str> = Vec::with_capacity(domains.len());
    for domain in domains {
        PublicGatewayConfig::validate_base_domain(domain)?;
        if sorted_domains
            .iter()
            .any(|existing| crate::instance_registry::public_domains_overlap(existing, domain))
        {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "shared gateway domains conflict",
            ));
        }
        sorted_domains.push(domain);
    }
    sorted_domains.sort_unstable();
    #[cfg(unix)]
    if [admin_socket, upstream_socket, provider_socket]
        .into_iter()
        .any(|path| !crate::instance_control::unix_socket_path_is_valid(path))
    {
        return Err(invalid_path());
    }
    #[cfg(windows)]
    if [admin_socket, upstream_socket, provider_socket]
        .into_iter()
        .any(|path| open_compute_host::validate_pipe_name(&path.to_string_lossy()).is_err())
    {
        return Err(invalid_path());
    }
    let storage = quoted(&gateway_dir.join("storage"))?;
    #[cfg(unix)]
    let (admin_block, upstream_block, provider) = {
        let admin = quoted_url("unix/", admin_socket)?;
        let upstream = quoted_url("unix/", upstream_socket)?;
        let provider = quoted(provider_socket)?;
        (
            format!("    admin {admin}\n"),
            format!(
                "    reverse_proxy {upstream} {{\n        header_up Host {{host}}\n        header_up -Forwarded\n        header_up -X-Forwarded-*\n        header_up -CF-Connecting-IP\n        header_up CF-Connecting-IP {{remote_ip}}\n        header_up -X-Open-Compute-*\n        transport http {{\n            dial_timeout 2s\n        }}\n    }}\n"
            ),
            provider,
        )
    };
    #[cfg(windows)]
    let (admin_block, upstream_block, provider) = {
        let admin_pipe = pipe_literal(admin_socket)?;
        let upstream_pipe = pipe_literal(upstream_socket)?;
        let provider_pipe = pipe_literal(provider_socket)?;
        (
            format!("    admin \"npipe/{admin_pipe}\" {{\n        origins localhost\n    }}\n"),
            format!(
                "    reverse_proxy \"npipe/{upstream_pipe}\" {{\n        flush_interval -1\n        header_up Host {{http.request.hostport}}\n        header_up -Forwarded\n        header_up -X-Forwarded-*\n        header_up -CF-Connecting-IP\n        header_up CF-Connecting-IP {{remote_ip}}\n        header_up -X-Open-Compute-*\n        transport npipe {{\n            dial_timeout 2s\n        }}\n    }}\n"
            ),
            format!("\"{provider_pipe}\""),
        )
    };
    let mut entrypoint = format!(
        "# Generated by ocd. Do not edit.\nimport {}\n",
        quoted(managed_path)?
    );
    for file in &shared.caddy {
        entrypoint.push_str(&format!("import {}\n", quoted(&file.caddy_file)?));
    }
    let listen = shared.https_listen;
    let bind = match listen.ip() {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    };
    let proxy_protocol = if shared.proxy_protocol_from.is_empty() {
        String::new()
    } else {
        let peers = shared
            .proxy_protocol_from
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "        listener_wrappers {{\n            proxy_protocol {{\n                timeout 2s\n                allow {peers}\n                fallback_policy reject\n            }}\n            tls\n        }}\n"
        )
    };
    let mut managed = format!(
        "# Generated by ocd. Do not edit.\n{{\n{admin_block}    persist_config off\n    storage file_system {storage}\n    auto_https disable_redirects\n    https_port {port}\n    acme_ca {ACME_CA}\n    default_bind {bind}\n    servers {listen} {{\n        protocols h1 h2\n        strict_sni_host on\n{proxy_protocol}    }}\n}}\n\n",
        port = listen.port(),
    );
    for base in sorted_domains {
        managed.push_str(&format!(
            "https://*.{base}:{port} {{\n    tls {{\n        dns opencompute {provider}\n    }}\n{upstream_block}}}\n",
            port = listen.port(),
        ));
    }
    Ok((managed, entrypoint))
}

#[cfg(windows)]
fn pipe_literal(path: &Path) -> Result<String, PlatformError> {
    let raw = path.to_str().ok_or_else(invalid_path)?;
    open_compute_host::validate_pipe_name(raw).map_err(|_| invalid_path())?;
    Ok(raw.to_owned())
}

#[cfg(unix)]
fn quoted_url(scheme: &str, path: &Path) -> Result<String, PlatformError> {
    if !path.is_absolute() {
        return Err(invalid_path());
    }
    let path = path.to_str().ok_or_else(invalid_path)?;
    quoted_text(&format!("{scheme}{path}"))
}

fn quoted(path: &Path) -> Result<String, PlatformError> {
    if !path.is_absolute() {
        return Err(invalid_path());
    }
    let path = path.to_str().ok_or_else(invalid_path)?;
    quoted_text(path)
}

fn quoted_text(value: &str) -> Result<String, PlatformError> {
    if value.chars().any(char::is_control) {
        return Err(invalid_path());
    }
    Ok(format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

fn invalid_path() -> PlatformError {
    PlatformError::new(
        ErrorCode::ConfigPathInvalid,
        "public gateway path is invalid",
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn projection_has_one_private_upstream_and_ordered_operator_imports() {
        let config = PublicGatewayConfig {
            base_domain: "compute.example.com".into(),
            shared: DaemonGatewayConfig {
                ingress_ipv4: vec!["203.0.113.10".parse().unwrap()],
                ingress_ipv6: Vec::new(),
                https_listen: "127.0.0.1:8443".parse().unwrap(),
                challenge_dns_listen: "127.0.0.1:8053".parse().unwrap(),
                proxy_protocol_from: vec!["192.0.2.0/24".parse().unwrap()],
                caddy: vec![
                    open_compute_core::CaddyFileConfig {
                        caddy_file: "/src/test/gateway/sites/first.caddyfile".into(),
                    },
                    open_compute_core::CaddyFileConfig {
                        caddy_file: "/src/test/gateway/sites/second.caddyfile".into(),
                    },
                ],
            },
        };
        let (managed, entrypoint) = render(
            &config.shared,
            std::slice::from_ref(&config.base_domain),
            Path::new("/data/gateway"),
            Path::new("/data/gateway/run/admin.sock"),
            Path::new("/data/runtime/gateway-upstream.sock"),
            Path::new("/data/gateway/run/challenge-provider.sock"),
        )
        .unwrap();
        assert_eq!(
            managed,
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../test/gateway/managed.caddyfile"
            ))
        );
        assert_eq!(
            entrypoint,
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../test/gateway/Caddyfile"
            ))
        );
        assert!(managed.contains("https://*.compute.example.com:8443"));
        assert!(managed.contains("admin \"unix//data/gateway/run/admin.sock\""));
        assert!(managed.contains("reverse_proxy \"unix//data/runtime/gateway-upstream.sock\""));
        assert!(managed.contains("dns opencompute \"/data/gateway/run/challenge-provider.sock\""));
        assert!(managed.contains("allow 192.0.2.0/24"));
        assert!(managed.contains("protocols h1 h2"));
        assert!(managed.contains("https_port 8443"));
        assert!(
            entrypoint.find("managed.caddyfile").unwrap()
                < entrypoint.find("first.caddyfile").unwrap()
        );
        assert!(
            entrypoint.find("first.caddyfile").unwrap()
                < entrypoint.find("second.caddyfile").unwrap()
        );
        let temp = tempfile::tempdir().unwrap();
        let gateway = temp.path().join("gateway");
        open_compute_storage::fs::ensure_dir_secure(&gateway).unwrap();
        let (expected_managed, expected_entrypoint) = render(
            &config.shared,
            std::slice::from_ref(&config.base_domain),
            &gateway,
            Path::new("/data/gateway/run/admin.sock"),
            Path::new("/data/runtime/gateway-upstream.sock"),
            Path::new("/data/gateway/run/challenge-provider.sock"),
        )
        .unwrap();
        write_managed(
            &config.shared,
            std::slice::from_ref(&config.base_domain),
            &gateway,
            Path::new("/data/gateway/run/admin.sock"),
            Path::new("/data/runtime/gateway-upstream.sock"),
            Path::new("/data/gateway/run/challenge-provider.sock"),
        )
        .unwrap();
        for (name, expected) in [
            ("managed.caddyfile", expected_managed),
            ("Caddyfile", expected_entrypoint),
        ] {
            let path = gateway.join(name);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert!(
            render(
                &config.shared,
                std::slice::from_ref(&config.base_domain),
                Path::new("/data/gateway"),
                Path::new("/data/gateway/run/admin.sock"),
                Path::new("relative.sock"),
                Path::new("/data/gateway/run/challenge-provider.sock"),
            )
            .is_err()
        );
        let long_socket = Path::new("/tmp").join("x".repeat(100));
        assert!(
            render(
                &config.shared,
                std::slice::from_ref(&config.base_domain),
                Path::new("/data/gateway"),
                &long_socket,
                Path::new("/data/runtime/gateway-upstream.sock"),
                Path::new("/data/gateway/run/challenge-provider.sock"),
            )
            .is_err()
        );

        let mut direct = config.clone();
        direct.shared.proxy_protocol_from.clear();
        let (managed, _) = render(
            &direct.shared,
            &[direct.base_domain.clone()],
            Path::new("/data/gateway"),
            Path::new("/data/gateway/run/admin.sock"),
            Path::new("/data/runtime/gateway-upstream.sock"),
            Path::new("/data/gateway/run/challenge-provider.sock"),
        )
        .unwrap();
        assert!(!managed.contains("proxy_protocol {"));
        direct.shared.caddy[0].caddy_file = "/tmp/site.caddyfile\nimport /tmp/unsafe".into();
        assert_eq!(
            render(
                &direct.shared,
                &[direct.base_domain.clone()],
                Path::new("/data/gateway"),
                Path::new("/data/gateway/run/admin.sock"),
                Path::new("/data/runtime/gateway-upstream.sock"),
                Path::new("/data/gateway/run/challenge-provider.sock"),
            )
            .unwrap_err()
            .code(),
            ErrorCode::ConfigPathInvalid
        );
    }

    #[test]
    fn shared_projection_uses_one_listener_and_disjoint_domain_sites() {
        let first = PublicGatewayConfig {
            base_domain: "a.example.com".to_owned(),
            shared: DaemonGatewayConfig {
                ingress_ipv4: vec!["203.0.113.10".parse().unwrap()],
                ingress_ipv6: Vec::new(),
                https_listen: "127.0.0.1:8443".parse().unwrap(),
                challenge_dns_listen: "127.0.0.1:8053".parse().unwrap(),
                proxy_protocol_from: Vec::new(),
                caddy: Vec::new(),
            },
        };
        let mut second = first.clone();
        second.base_domain = "b.example.net".to_owned();
        let sockets = [
            Path::new("/data/run/admin.sock"),
            Path::new("/data/run/upstream.sock"),
            Path::new("/data/run/dns.sock"),
        ];
        let (managed, _) = render(
            &first.shared,
            &[second.base_domain.clone(), first.base_domain.clone()],
            Path::new("/data/gateway"),
            sockets[0],
            sockets[1],
            sockets[2],
        )
        .unwrap();
        assert_eq!(managed.matches("    admin ").count(), 1);
        assert_eq!(managed.matches("reverse_proxy ").count(), 2);
        assert!(
            managed.find("*.a.example.com").unwrap() < managed.find("*.b.example.net").unwrap()
        );
        let (empty, _) = render(
            &first.shared,
            &[],
            Path::new("/data/gateway"),
            sockets[0],
            sockets[1],
            sockets[2],
        )
        .unwrap();
        assert_eq!(empty.matches("reverse_proxy ").count(), 0);
        second.base_domain = "nested.a.example.com".to_owned();
        assert!(
            render(
                &first.shared,
                &[first.base_domain.clone(), second.base_domain.clone()],
                Path::new("/data/gateway"),
                sockets[0],
                sockets[1],
                sockets[2]
            )
            .is_err()
        );
        second.base_domain = "b.example.net".to_owned();
        second.shared.ingress_ipv4.clear();
        assert!(
            render(
                &second.shared,
                &[first.base_domain, second.base_domain],
                Path::new("/data/gateway"),
                sockets[0],
                sockets[1],
                sockets[2]
            )
            .is_err()
        );
    }
}
