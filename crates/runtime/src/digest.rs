//! Deterministic static-config input digest.

use crate::compile::ConfigRole;
use crate::fsutil::{
    MAX_ASSETS_TOTAL_BYTES, contained_in, hex_sha256, list_files_sorted, open_dir,
    read_regular_file,
};
use crate::verify::VerifiedRuntime;
use open_compute_core::{DurableObjectsConfig, ErrorCode, PlatformError};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[cfg(unix)]
const DIGEST_TAG: &[u8] = b"open-compute-static-config-v1\0";
#[cfg(windows)]
const DIGEST_TAG: &[u8] = b"open-compute-static-config-v1-win-mtls\0";
pub(crate) const SYSTEM_COMPATIBILITY_DATE_PLACEHOLDER: &str =
    "__OPEN_COMPUTE_SYSTEM_COMPATIBILITY_DATE__";
pub(crate) const SYSTEM_COMPATIBILITY_FLAGS_PLACEHOLDER: &str =
    "__OPEN_COMPUTE_SYSTEM_COMPATIBILITY_FLAGS__";
pub(crate) const SYSTEM_COMPATIBILITY_FLAGS_JSON_PLACEHOLDER: &str =
    "__OPEN_COMPUTE_SYSTEM_COMPATIBILITY_FLAGS_JSON__";
type DurableObjectPolicyPlaceholder = (&'static str, fn(&DurableObjectsConfig) -> String);
const DO_POLICY_PLACEHOLDERS: [DurableObjectPolicyPlaceholder; 6] = [
    ("__OPEN_COMPUTE_DO_MAX_OBJECT_NAME_BYTES__", |v| {
        v.max_object_name_bytes.to_string()
    }),
    ("__OPEN_COMPUTE_DO_MAX_FETCH_BODY_BYTES__", |v| {
        v.max_fetch_body_bytes.to_string()
    }),
    ("__OPEN_COMPUTE_DO_DISPATCH_TIMEOUT_MS__", |v| {
        v.dispatch_timeout_ms.to_string()
    }),
    ("__OPEN_COMPUTE_DO_MAX_IN_FLIGHT_DISPATCHES__", |v| {
        v.max_in_flight_dispatches.to_string()
    }),
    ("__OPEN_COMPUTE_DO_DISK_STOP_WRITES_FREE_BYTES__", |v| {
        v.disk_stop_writes_free_bytes.to_string()
    }),
    ("__OPEN_COMPUTE_DO_DISK_DEGRADED_FREE_BYTES__", |v| {
        v.disk_degraded_free_bytes.to_string()
    }),
];

/// Platform release identity mixed into the config digest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlatformReleaseMeta {
    /// Platform binary/release version string.
    pub version: String,
}

/// Inputs hashed into the compiled-config cache key.
#[derive(Debug)]
pub(crate) struct DigestInputs<'a> {
    /// Checked-in config constant selected for this process.
    pub role: ConfigRole,
    /// Packaged Cap'n Proto template.
    pub config_template: &'a [u8],
    /// Sorted (relative path, bytes) system workers.
    pub workers: &'a [(String, Vec<u8>)],
    /// Raw lock file bytes.
    pub lock_bytes: &'a [u8],
    /// Verified runtime metadata.
    pub runtime: &'a VerifiedRuntime,
    /// Platform release metadata.
    pub platform: &'a PlatformReleaseMeta,
    /// Token-substituted Cap'n Proto text.
    pub rendered: &'a [u8],
}

/// Compute the schema-tagged SHA-256 hex digest.
#[must_use]
pub(crate) fn config_input_digest(inputs: &DigestInputs<'_>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(DIGEST_TAG);
    put_bytes(&mut hasher, inputs.role.constant().as_bytes());
    put_bytes(&mut hasher, inputs.config_template);
    put_u64(&mut hasher, inputs.workers.len() as u64);
    for (name, bytes) in inputs.workers {
        put_bytes(&mut hasher, name.as_bytes());
        put_bytes(&mut hasher, bytes);
    }
    put_bytes(&mut hasher, inputs.lock_bytes);
    put_bytes(&mut hasher, inputs.runtime.target().as_bytes());
    put_bytes(&mut hasher, inputs.runtime.release().as_bytes());
    put_bytes(&mut hasher, inputs.runtime.binary_sha256().as_bytes());
    put_bytes(&mut hasher, inputs.runtime.version_output().as_bytes());
    put_bytes(&mut hasher, inputs.platform.version.as_bytes());
    put_bytes(&mut hasher, inputs.rendered);
    hex_sha256(&hasher.finalize().into())
}

fn put_u64(hasher: &mut Sha256, value: u64) {
    hasher.update(value.to_be_bytes());
}

fn put_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    put_u64(hasher, bytes.len() as u64);
    hasher.update(bytes);
}

type WorkerFiles = Vec<(String, Vec<u8>)>;

pub(crate) fn load_assets(
    assets_dir: &Path,
) -> Result<(Vec<u8>, WorkerFiles, PathBuf), PlatformError> {
    #[cfg(windows)]
    let assets_dir_buf = crate::fsutil::normalize_disk_path(assets_dir);
    #[cfg(windows)]
    let assets_dir = assets_dir_buf.as_path();
    crate::fsutil::require_absolute(assets_dir)?;
    let _ = open_dir(assets_dir)?;
    let config_path = assets_dir.join("config.capnp");
    contained_in(assets_dir, &config_path)?;
    let template = read_regular_file(&config_path)?;
    let workers_dir = assets_dir.join("dist");
    contained_in(assets_dir, &workers_dir)?;
    let files = list_files_sorted(&workers_dir)?;
    let mut workers = Vec::new();
    let mut total = template.len() as u64;
    for path in files {
        contained_in(assets_dir, &path)?;
        let rel = path
            .strip_prefix(assets_dir)
            .map_err(|_| {
                PlatformError::new(
                    ErrorCode::PathInvalid,
                    "system worker is not under the assets directory",
                )
            })?
            .to_string_lossy()
            .replace('\\', "/");
        // manifest.json records build-time inputs (such as bun.lock) for build verification
        // and is never loaded by workerd or hashed into runtime asset / cache identity.
        if rel == "dist/manifest.json" {
            continue;
        }
        let bytes = read_regular_file(&path)?;
        total = total.saturating_add(bytes.len() as u64);
        if total > MAX_ASSETS_TOTAL_BYTES {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "file exceeds the configured size bound",
            ));
        }
        workers.push((rel, bytes));
    }
    workers.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    if workers.is_empty() {
        return Err(PlatformError::new(
            ErrorCode::ConfigCompileFailed,
            "system worker sources are missing",
        ));
    }
    Ok((template, workers, config_path))
}

/// Compute a deterministic SHA-256 over the packaged runtime template and system Workers.
pub fn runtime_assets_sha256(assets_dir: &Path) -> Result<String, PlatformError> {
    let (template, workers, _) = load_assets(assets_dir)?;
    Ok(asset_bytes_sha256(&template, &workers))
}

fn asset_bytes_sha256(template: &[u8], workers: &[(String, Vec<u8>)]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"open-compute/runtime-assets/v1\0");
    put_bytes(&mut hasher, template);
    put_u64(&mut hasher, workers.len() as u64);
    for (name, bytes) in workers {
        put_bytes(&mut hasher, name.as_bytes());
        put_bytes(&mut hasher, bytes);
    }
    hex::encode(hasher.finalize())
}

pub(crate) fn render_config(template: &str, socket: &Path) -> Result<String, PlatformError> {
    if template.matches("__OPEN_COMPUTE_INGRESS_ADDRESS__").count() != 1 {
        return Err(PlatformError::new(
            ErrorCode::ConfigCompileFailed,
            "config template must contain one ingress address placeholder",
        ));
    }
    #[cfg(unix)]
    let address = {
        validate_socket_path(socket)?;
        format!(
            "unix:{}",
            socket.to_str().ok_or_else(|| PlatformError::new(
                ErrorCode::ConfigInvalid,
                "Unix socket path is not UTF-8"
            ))?
        )
    };
    #[cfg(windows)]
    let address = {
        let _ = socket;
        // Static compiled template stays secret-free; runtime injects ephemeral loopback mTLS
        // and keypairs in memory via Cap'n Proto before writing to workerd stdin.
        "127.0.0.1:0".to_owned()
    };
    // JSON string escaping also escapes the characters significant in Cap'n Proto text.
    Ok(template.replace(
        "\"__OPEN_COMPUTE_INGRESS_ADDRESS__\"",
        &serde_json::to_string(&address).map_err(|_| {
            PlatformError::new(ErrorCode::ConfigInvalid, "ingress address is invalid")
        })?,
    ))
}

/// Named Unix sockets must fit every supported host before config rendering or binding.
pub fn validate_socket_path(path: &Path) -> Result<(), PlatformError> {
    #[cfg(unix)]
    {
        if !path.is_absolute()
            || path.to_str().is_none()
            || path.as_os_str().as_encoded_bytes().len() > 103
            || path.as_os_str().as_encoded_bytes().contains(&0)
        {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "Unix socket path must be absolute and at most 103 bytes",
            ));
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let raw = path.to_str().ok_or_else(|| {
            PlatformError::new(
                ErrorCode::ConfigInvalid,
                "ingress endpoint path must be valid UTF-8",
            )
        })?;
        if raw.is_empty() || raw.contains('\0') {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "ingress endpoint path is invalid",
            ));
        }
        if let Some(rest) = raw
            .get(..r"\\.\pipe\".len())
            .filter(|prefix| prefix.eq_ignore_ascii_case(r"\\.\pipe\"))
            .map(|_| &raw[r"\\.\pipe\".len()..])
        {
            if rest.is_empty() {
                return Err(PlatformError::new(
                    ErrorCode::ConfigInvalid,
                    "named pipe path must include a pipe name",
                ));
            }
            return open_compute_host::validate_pipe_name(rest).map_err(|_| {
                PlatformError::new(ErrorCode::ConfigInvalid, "named pipe name is invalid")
            });
        }
        if !path.is_absolute() || raw.len() > 260 {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "endpoint path must be absolute",
            ));
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
pub(crate) fn digest_for(
    assets_dir: &Path,
    lock_bytes: &[u8],
    runtime: &VerifiedRuntime,
    platform: &PlatformReleaseMeta,
    ingress_socket: &Path,
) -> Result<(String, String, WorkerFiles), PlatformError> {
    digest_for_with_policy(
        assets_dir,
        lock_bytes,
        runtime,
        platform,
        ingress_socket,
        &DurableObjectsConfig::default(),
        None,
        ConfigRole::Runtime,
    )
}

pub(crate) fn digest_for_with_policy(
    assets_dir: &Path,
    lock_bytes: &[u8],
    runtime: &VerifiedRuntime,
    platform: &PlatformReleaseMeta,
    ingress_socket: &Path,
    durable_objects: &DurableObjectsConfig,
    container_provider: Option<&crate::ContainerProviderConfig>,
    role: ConfigRole,
) -> Result<(String, String, WorkerFiles), PlatformError> {
    let (template, workers, _) = load_assets(assets_dir)?;
    let template_str = std::str::from_utf8(&template).map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigCompileFailed,
            "config template is not UTF-8",
        )
    })?;
    let rendered = render_config(template_str, ingress_socket)?;
    let rendered = render_do_policy(rendered, durable_objects)?;
    let rendered = crate::container_provider::render(&rendered, container_provider)?;
    let rendered = render_lock_compatibility(rendered, runtime.lock())?;
    let digest = config_input_digest(&DigestInputs {
        role,
        config_template: &template,
        workers: &workers,
        lock_bytes,
        runtime,
        platform,
        rendered: rendered.as_bytes(),
    });
    Ok((digest, rendered, workers))
}

pub(crate) fn render_lock_compatibility(
    mut rendered: String,
    lock: &crate::lock::RuntimeLock,
) -> Result<String, PlatformError> {
    for (placeholder, expected) in [
        (SYSTEM_COMPATIBILITY_DATE_PLACEHOLDER, 1_usize),
        (SYSTEM_COMPATIBILITY_FLAGS_PLACEHOLDER, 3),
        (SYSTEM_COMPATIBILITY_FLAGS_JSON_PLACEHOLDER, 1),
    ] {
        if rendered.matches(placeholder).count() != expected {
            return Err(PlatformError::new(
                ErrorCode::ConfigCompileFailed,
                "config template must contain each lock compatibility placeholder exactly once",
            ));
        }
    }
    let date = lock.system_compatibility_date.as_str();
    if date.bytes().any(|b| !b.is_ascii_digit() && b != b'-') {
        return Err(PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "compatibility date is not safe to render into Cap'n Proto",
        ));
    }
    let system_flags = &lock.system_compatibility_flags;
    let system_json = capnp_escaped_json(system_flags)?;
    rendered = rendered.replace(SYSTEM_COMPATIBILITY_DATE_PLACEHOLDER, date);
    rendered = rendered.replace(
        SYSTEM_COMPATIBILITY_FLAGS_PLACEHOLDER,
        &capnp_text_list(system_flags)?,
    );
    rendered = rendered.replace(SYSTEM_COMPATIBILITY_FLAGS_JSON_PLACEHOLDER, &system_json);
    if rendered.contains(SYSTEM_COMPATIBILITY_DATE_PLACEHOLDER)
        || rendered.contains(SYSTEM_COMPATIBILITY_FLAGS_PLACEHOLDER)
        || rendered.contains(SYSTEM_COMPATIBILITY_FLAGS_JSON_PLACEHOLDER)
    {
        return Err(PlatformError::new(
            ErrorCode::ConfigCompileFailed,
            "config template still contains a lock compatibility placeholder",
        ));
    }
    Ok(rendered)
}

fn capnp_text_list(flags: &[String]) -> Result<String, PlatformError> {
    let mut items = Vec::with_capacity(flags.len());
    for flag in flags {
        require_renderable_flag(flag)?;
        items.push(format!("\"{flag}\""));
    }
    Ok(format!("[{}]", items.join(", ")))
}

fn capnp_escaped_json(flags: &[String]) -> Result<String, PlatformError> {
    for flag in flags {
        require_renderable_flag(flag)?;
    }
    let json = serde_json::to_string(flags).map_err(|_| {
        PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "required compatibility flags could not be encoded",
        )
    })?;
    Ok(json.replace('\\', "\\\\").replace('"', "\\\""))
}

fn require_renderable_flag(flag: &str) -> Result<(), PlatformError> {
    if flag.is_empty() || !flag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "compatibility flag is not safe to render into Cap'n Proto",
        ));
    }
    Ok(())
}

fn render_do_policy(
    mut rendered: String,
    durable_objects: &DurableObjectsConfig,
) -> Result<String, PlatformError> {
    for (placeholder, value) in DO_POLICY_PLACEHOLDERS {
        if rendered.matches(placeholder).count() != 1 {
            return Err(PlatformError::new(
                ErrorCode::ConfigCompileFailed,
                "config template must contain each Durable Object policy placeholder exactly once",
            ));
        }
        rendered = rendered.replace(placeholder, &value(durable_objects));
    }
    Ok(rendered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock::{
        PyodideBundlePin, RuntimeLock, RuntimeTarget, WorkersSdkPin, WorkersTypesPin,
    };
    use std::collections::BTreeMap;

    const TEMPLATE: &str = include_str!("../../../packages/runtime/config.capnp");

    fn lock(system: &[&str]) -> RuntimeLock {
        RuntimeLock {
            schema_version: 4,
            release: "v1.20260830.1".to_owned(),
            revision: "e9dda5963aba7ee4323960db795690ec78fec118".to_owned(),
            source: crate::lock::RuntimeSourcePin {
                repository: "https://github.com/elliothux/workerd".to_owned(),
                upstream_base: "dd8133e9b9656fb39f1434247a80aa7a249ee204".to_owned(),
                build_inputs: BTreeMap::from([
                    ("bazel".to_owned(), "9.2.0".to_owned()),
                    ("target".to_owned(), "//src/workerd/server:workerd".to_owned()),
                    ("mode".to_owned(), "opt".to_owned()),
                ]),
            },
            expected_version_output: "workerd 2026-08-30".to_owned(),
            system_compatibility_date: "2026-09-08".to_owned(),
            system_compatibility_flags: system.iter().map(|flag| (*flag).to_owned()).collect(),
            binary_maximum_compatibility_date: "2026-09-25".to_owned(),
            compatibility_catalog: crate::lock::CompatibilityCatalogPin {
                schema_version: 1,
                sha256: "ee".repeat(32),
            },
            process_flags: vec!["--experimental".to_owned()],
            pyodide_bundle: PyodideBundlePin {
                version: "314.0.6_2026-08-17_2".to_owned(),
                file_name: "pyodide_314.0.6_2026-08-17_2.capnp.bin".to_owned(),
                archive_name: "pyodide_314.0.6_2026-08-17_2.capnp.bin.gz".to_owned(),
                archive_sha256: "cc".repeat(32),
                bundle_sha256: "dd".repeat(32),
            },
            workers_types: WorkersTypesPin {
                version: "5.20260830.1".to_owned(),
                git_head: "e9dda5963aba7ee4323960db795690ec78fec118".to_owned(),
                package_sha256: "aa".repeat(32),
                ast_sha256: "bb".repeat(32),
            },
            workers_sdk: WorkersSdkPin {
                revision: "f8085545bcaa2c639f171c25e4424685036a0e10".to_owned(),
                cf_version: "1.0.0-beta.12".to_owned(),
                vite_plugin_version: "1.54.2".to_owned(),
            },
            targets: BTreeMap::from([(
                "darwin-arm64".to_owned(),
                RuntimeTarget {
                    archive_name: "workerd-darwin-arm64.gz".to_owned(),
                    archive_url: "https://github.com/elliothux/workerd/releases/download/v1.20260830.1/workerd-darwin-arm64.gz".to_owned(),
                    archive_sha256: "aa".repeat(32),
                    binary_sha256: "bb".repeat(32),
                },
            )]),
        }
    }

    #[test]
    fn packaged_template_renders_durable_object_reserves_in_bytes() {
        let policy = DurableObjectsConfig {
            disk_stop_writes_free_bytes: 2_345_678_901,
            disk_degraded_free_bytes: 12_345_678_901,
            ..DurableObjectsConfig::default()
        };
        let rendered = render_do_policy(TEMPLATE.to_owned(), &policy).unwrap();
        assert!(rendered.contains(r#"const doDiskStopWritesFreeBytes :Text = "2345678901";"#));
        assert!(rendered.contains(r#"const doDiskDegradedFreeBytes :Text = "12345678901";"#));
    }

    #[test]
    fn packaged_template_has_one_system_worker_compatibility_authority() {
        assert_eq!(
            TEMPLATE
                .matches(SYSTEM_COMPATIBILITY_DATE_PLACEHOLDER)
                .count(),
            1
        );
        assert_eq!(
            TEMPLATE
                .matches(SYSTEM_COMPATIBILITY_FLAGS_PLACEHOLDER)
                .count(),
            3
        );
        assert_eq!(
            TEMPLATE
                .matches(SYSTEM_COMPATIBILITY_FLAGS_JSON_PLACEHOLDER)
                .count(),
            1
        );
        let lock = lock(&["experimental", "service_binding_extra_handlers"]);
        let first = render_lock_compatibility(TEMPLATE.to_owned(), &lock).unwrap();
        let second = render_lock_compatibility(TEMPLATE.to_owned(), &lock).unwrap();
        assert_eq!(first, second);
        assert_eq!(
            first
                .matches("compatibilityDate = .systemCompatibilityDate")
                .count(),
            5
        );
        assert_eq!(
            first
                .matches(
                    r#"compatibilityFlags = ["experimental", "service_binding_extra_handlers"]"#
                )
                .count(),
            3
        );
        assert!(first.contains(r#"const systemCompatibilityDate :Text = "2026-09-08";"#));
        assert!(
            first
                .contains(r#"const systemCompatibilityFlagsJson :Text = "[\"experimental\",\"service_binding_extra_handlers\"]";"#)
        );
        assert!(!first.contains(SYSTEM_COMPATIBILITY_DATE_PLACEHOLDER));
        assert!(!first.contains(SYSTEM_COMPATIBILITY_FLAGS_PLACEHOLDER));
        assert!(!first.contains(SYSTEM_COMPATIBILITY_FLAGS_JSON_PLACEHOLDER));
    }

    #[test]
    fn lock_rendering_is_fail_closed_for_missing_duplicate_and_unsafe_placeholders() {
        let lock = lock(&["experimental"]);
        assert_eq!(
            render_lock_compatibility("no placeholders".to_owned(), &lock)
                .unwrap_err()
                .code(),
            ErrorCode::ConfigCompileFailed
        );
        let duplicated = TEMPLATE.replacen(
            SYSTEM_COMPATIBILITY_DATE_PLACEHOLDER,
            &format!(
                "{SYSTEM_COMPATIBILITY_DATE_PLACEHOLDER}{SYSTEM_COMPATIBILITY_DATE_PLACEHOLDER}"
            ),
            1,
        );
        assert_eq!(
            render_lock_compatibility(duplicated, &lock)
                .unwrap_err()
                .code(),
            ErrorCode::ConfigCompileFailed
        );
        let mut unsafe_lock = lock.clone();
        unsafe_lock.system_compatibility_flags = vec!["bad-flag".to_owned()];
        assert_eq!(
            render_lock_compatibility(TEMPLATE.to_owned(), &unsafe_lock)
                .unwrap_err()
                .code(),
            ErrorCode::RuntimeInvalid
        );
    }

    #[test]
    fn system_compatibility_flags_preserve_the_formal_lock_order() {
        let first = lock(&["service_binding_extra_handlers", "experimental"]);
        let second = lock(&["experimental", "service_binding_extra_handlers"]);
        let rendered_first = render_lock_compatibility(TEMPLATE.to_owned(), &first).unwrap();
        let rendered_second = render_lock_compatibility(TEMPLATE.to_owned(), &second).unwrap();
        assert_eq!(
            rendered_first
                .matches(
                    r#"compatibilityFlags = ["service_binding_extra_handlers", "experimental"]"#
                )
                .count(),
            3
        );
        assert_eq!(
            rendered_second
                .matches(
                    r#"compatibilityFlags = ["experimental", "service_binding_extra_handlers"]"#
                )
                .count(),
            3
        );
    }

    #[test]
    fn runtime_assets_digest_ignores_build_manifest_inputs_and_tracks_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("config.capnp"), b"const a :Text = \"v1\";\n").unwrap();
        std::fs::create_dir(root.join("dist")).unwrap();
        std::fs::write(
            root.join("dist/worker.js"),
            b"export default { fetch() { return new Response('ok'); } };\n",
        )
        .unwrap();
        std::fs::write(
            root.join("dist/manifest.json"),
            br#"{"schemaVersion":1,"inputs":{"bun.lock":"aaaa"},"sources":{"worker.js":"1111"}}"#,
        )
        .unwrap();
        let initial = runtime_assets_sha256(root).unwrap();

        // Changing only bun.lock in manifest.json leaves runtime asset identity unchanged.
        std::fs::write(
            root.join("dist/manifest.json"),
            br#"{"schemaVersion":1,"inputs":{"bun.lock":"bbbb"},"sources":{"worker.js":"1111"}}"#,
        )
        .unwrap();
        assert_eq!(runtime_assets_sha256(root).unwrap(), initial);

        // Removing manifest.json produces the same runtime asset identity.
        std::fs::remove_file(root.join("dist/manifest.json")).unwrap();
        assert_eq!(runtime_assets_sha256(root).unwrap(), initial);

        // Changing an actual runtime JS output invalidates the digest.
        std::fs::write(
            root.join("dist/worker.js"),
            b"export default { fetch() { return new Response('v2'); } };\n",
        )
        .unwrap();
        assert_ne!(runtime_assets_sha256(root).unwrap(), initial);
    }
}
