//! Shared helpers for integration tests.

#![allow(
    dead_code,
    reason = "each integration-test crate compiles this shared module with a different helper subset"
)]

use open_compute_core::PlatformConfig;
use open_compute_service::config_load::{LoadedConfig, load_platform_config};
use std::fs;
use std::path::Path;
use std::process::Command;

/// Drop serde default env references when credentials are file-only.
pub(crate) fn clear_file_only_s3_env_defaults(config: &mut PlatformConfig) {
    if let Some(s3) = config.object_storage.as_s3_mut() {
        s3.normalize_implicit_env_defaults();
    }
}

/// Load platform config without inheriting shell `S3_*` env names on file credentials.
pub(crate) fn load_file_only_platform_config(path: &Path) -> LoadedConfig {
    let mut loaded = load_platform_config(path).expect("platform config");
    clear_file_only_s3_env_defaults(&mut loaded.config);
    loaded
}

/// Prevent child `ocd` processes from seeing developer shell S3 credentials.
pub(crate) fn scrub_shell_s3_env(command: &mut Command) {
    command.env_remove("S3_ACCESS_KEY_ID");
    command.env_remove("S3_SECRET_ACCESS_KEY");
}

/// Apply owner-only permissions to a directory on Unix and Windows.
pub(crate) fn set_private_dir(path: &Path) {
    open_compute_host::set_private_dir_permissions(path).expect("set private dir permissions");
}

/// Apply owner-only permissions to a file on Unix and Windows.
pub(crate) fn set_private_file(path: &Path) {
    open_compute_host::set_private_file_permissions(path).expect("set private file permissions");
}

/// Apply owner-only executable permissions to a copied binary on Unix and Windows.
pub(crate) fn set_private_executable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o500))
            .expect("set private executable permissions");
    }
    #[cfg(windows)]
    open_compute_host::set_private_file_permissions(path)
        .expect("set private executable permissions");
}

/// Write bytes to a file and apply a POSIX mode on Unix (private ACL on Windows when owner-only).
pub(crate) fn write_file_mode(path: &Path, bytes: impl AsRef<[u8]>, mode: u32) {
    fs::write(path, bytes).expect("write fixture");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("fixture mode");
    }
    #[cfg(windows)]
    {
        if mode & 0o077 == 0 {
            open_compute_host::set_private_file_permissions(path)
                .expect("set private fixture permissions");
        }
    }
}

/// Set directory mode on Unix (private ACL on Windows when owner-only).
pub(crate) fn set_dir_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("dir mode");
    }
    #[cfg(windows)]
    {
        if mode & 0o077 == 0 {
            open_compute_host::set_private_dir_permissions(path)
                .expect("set private dir permissions");
        }
    }
}

/// Open a file for private append without exposing it to other users.
pub(crate) fn open_private_append(path: &Path) -> fs::File {
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options.open(path).expect("open private append log");
    #[cfg(windows)]
    open_compute_host::set_private_file_permissions(path).expect("set private log permissions");
    file
}

/// Valid absolute dummy data path for TOML fixtures that only inspect non-data sections.
pub(crate) const DUMMY_DATA_PATH: &str = if cfg!(windows) {
    "C:/open-compute-test"
} else {
    "/var/lib/open-compute"
};

/// Format a filesystem path as a quoted, properly escaped TOML string value.
pub(crate) fn toml_path(path: &Path) -> String {
    toml::Value::String(path.display().to_string()).to_string()
}

/// Canonicalize `path` while stripping Windows `\\?\` verbatim disk prefixes so results
/// match standard `C:\...` paths accepted by storage and config validation.
pub(crate) fn canonicalize_local(path: &Path) -> std::io::Result<std::path::PathBuf> {
    let canonical = fs::canonicalize(path)?;
    #[cfg(windows)]
    {
        use std::path::{Component, PathBuf, Prefix};
        let mut components = canonical.components();
        if let Some(Component::Prefix(prefix)) = components.next()
            && let Prefix::VerbatimDisk(drive) = prefix.kind()
        {
            let mut normalized = PathBuf::from(format!("{}:\\", char::from(drive)));
            for component in components {
                if !matches!(component, Component::RootDir) {
                    normalized.push(component.as_os_str());
                }
            }
            return Ok(normalized);
        }
    }
    Ok(canonical)
}

/// Create a temporary directory under `/tmp` on Unix (for short socket paths) or default temp dir on Windows.
pub(crate) fn short_tempdir() -> tempfile::TempDir {
    #[cfg(unix)]
    {
        tempfile::tempdir_in("/tmp").expect("short tempdir")
    }
    #[cfg(windows)]
    {
        tempfile::tempdir().expect("tempdir")
    }
}

/// Link a directory (`node_modules` etc.) using symlinks on Unix and symlink/junction on Windows.
pub(crate) fn link_dir(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).expect("symlink directory");
    #[cfg(windows)]
    {
        if let Err(err) = std::os::windows::fs::symlink_dir(target, link) {
            if err.raw_os_error() == Some(1314) {
                let status = Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(link)
                    .arg(target)
                    .status()
                    .expect("run mklink /J");
                assert!(
                    status.success(),
                    "mklink /J {} -> {} failed: {status}",
                    link.display(),
                    target.display()
                );
            } else {
                panic!(
                    "symlink_dir {} -> {} failed: {err}",
                    link.display(),
                    target.display()
                );
            }
        }
    }
}

/// Terminate a process forcibly by PID.
pub(crate) fn force_kill_pid(pid: u32) {
    #[cfg(unix)]
    {
        let status = Command::new("/bin/kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .expect("kill process");
        assert!(status.success(), "failed to SIGKILL pid {pid}");
    }
    #[cfg(windows)]
    {
        let status = Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .output()
            .expect("taskkill process");
        assert!(
            status.status.success(),
            "failed to kill pid {pid}: stdout={} stderr={}",
            String::from_utf8_lossy(&status.stdout),
            String::from_utf8_lossy(&status.stderr)
        );
    }
}

/// Check whether a process with `pid` is still alive.
pub(crate) fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let status = Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("probe process");
        status.success()
    }
    #[cfg(windows)]
    {
        let Ok(output) = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
        else {
            return false;
        };
        let text = String::from_utf8_lossy(&output.stdout);
        text.contains(&format!("\"{pid}\""))
    }
}

/// Format an executable filename with the platform suffix (`.exe` on Windows).
pub(crate) fn exe_name(stem: &str) -> String {
    if std::env::consts::EXE_EXTENSION.is_empty() {
        stem.to_owned()
    } else {
        format!("{stem}.{}", std::env::consts::EXE_EXTENSION)
    }
}

/// Bound internal runtime listeners and matching supervisor external addresses.
#[cfg(feature = "test-support")]
pub(crate) struct TestInternalListeners {
    pub(crate) source_listener: open_compute_service::http::InternalListener,
    pub(crate) binding_listener: open_compute_service::http::InternalListener,
    pub(crate) external_services: Vec<open_compute_runtime::ExternalServiceAddress>,
    #[cfg(windows)]
    pub(crate) mtls: std::sync::Arc<open_compute_runtime::mtls::GenerationMtls>,
}

#[cfg(feature = "test-support")]
impl TestInternalListeners {
    /// Bind runtime-source and binding-backend listeners using Unix sockets on Unix
    /// and ephemeral loopback mTLS listeners on Windows.
    pub(crate) async fn bind(dir: impl AsRef<Path>) -> Self {
        let dir = dir.as_ref();
        #[cfg(unix)]
        {
            let source_path = dir.join("source.sock");
            let binding_path = dir.join("binding.sock");
            let source_listener =
                open_compute_service::runtime_bridge::bind_runtime_source(&source_path)
                    .await
                    .expect("bind runtime source");
            let binding_listener = open_compute_service::bind_binding_backend(&binding_path)
                .await
                .expect("bind binding backend");
            let source_addr = source_listener.path().to_owned();
            let binding_addr = binding_listener.path().to_owned();
            let external_services = vec![
                open_compute_runtime::ExternalServiceAddress::unix("runtime-source", &source_addr)
                    .expect("runtime source addr"),
                open_compute_runtime::ExternalServiceAddress::unix(
                    "binding-backend",
                    &binding_addr,
                )
                .expect("binding backend addr"),
                open_compute_runtime::ExternalServiceAddress::unix(
                    "observability-backend",
                    &binding_addr,
                )
                .expect("observability backend addr"),
            ];
            Self {
                source_listener,
                binding_listener,
                external_services,
            }
        }
        #[cfg(windows)]
        {
            let _ = dir;
            let mtls = std::sync::Arc::new(
                open_compute_runtime::mtls::GenerationMtls::generate().expect("generate mTLS"),
            );
            let source_listener = open_compute_service::http::LoopbackMtlsListener::bind(
                mtls.callback_server_config_runtime_source(),
            )
            .expect("bind runtime source mTLS");
            let binding_listener = open_compute_service::http::LoopbackMtlsListener::bind(
                mtls.callback_server_config_binding_backend(),
            )
            .expect("bind binding backend mTLS");
            let external_services = vec![
                open_compute_runtime::ExternalServiceAddress::loopback_https(
                    "runtime-source",
                    source_listener.local_addr(),
                    open_compute_runtime::mtls::RUNTIME_SOURCE_DNS_SAN,
                )
                .expect("runtime source addr"),
                open_compute_runtime::ExternalServiceAddress::loopback_https(
                    "binding-backend",
                    binding_listener.local_addr(),
                    open_compute_runtime::mtls::BINDING_BACKEND_DNS_SAN,
                )
                .expect("binding backend addr"),
                open_compute_runtime::ExternalServiceAddress::loopback_https(
                    "observability-backend",
                    binding_listener.local_addr(),
                    open_compute_runtime::mtls::OBSERVABILITY_BACKEND_DNS_SAN,
                )
                .expect("observability backend addr"),
            ];
            Self {
                source_listener,
                binding_listener,
                external_services,
                mtls,
            }
        }
    }

    /// Construct a `WorkerdSupervisor` wired with these listeners' platform transport.
    pub(crate) fn build_supervisor<C, K, J>(
        &self,
        opts: open_compute_runtime::WorkerdSupervisorOptions<C, K, J>,
        directory_services: Vec<open_compute_runtime::DirectoryServicePath>,
        broker: Option<open_compute_runtime::HostExtensionBrokerRegistry>,
    ) -> open_compute_runtime::WorkerdSupervisor
    where
        C: open_compute_runtime::ConfigCompiler,
        K: open_compute_core::Clock + 'static,
        J: open_compute_runtime::JitterRng + 'static,
    {
        #[cfg(unix)]
        {
            match broker {
                Some(registry) => {
                    open_compute_runtime::WorkerdSupervisor::new_with_host_extension_broker(
                        opts,
                        self.external_services.clone(),
                        directory_services,
                        registry,
                    )
                }
                None => open_compute_runtime::WorkerdSupervisor::new(
                    opts,
                    self.external_services.clone(),
                    directory_services,
                ),
            }
        }
        #[cfg(windows)]
        {
            open_compute_runtime::WorkerdSupervisor::new_with_mtls(
                opts,
                self.external_services.clone(),
                directory_services,
                broker.or_else(|| Some(open_compute_runtime::HostExtensionBrokerRegistry::new())),
                self.mtls.clone(),
            )
        }
    }
}
