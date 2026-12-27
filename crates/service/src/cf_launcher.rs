//! Thin project-local Cf process launcher.

use crate::config_load::load_platform_config_for_scope_from;
use crate::instance_control::{
    CONTROL_SCHEMA_VERSION, GenerationDescriptor, probe_status, runtime_dir_for,
};
use crate::instance_ops::{resolve_online_instance, running_instances};
use crate::instance_registry::ServiceScope;
use crate::instance_registry::{InstanceRecord, InstanceRegistry};
use crate::target_http::{TargetHttp, fetch_capabilities_at};
use crate::target_registry::{TargetRegistry, read_target_token};
use open_compute_core::{
    ErrorCode, InstanceId, InstanceSelector, PlatformError, SecretString, TargetName,
};
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const REMOVED_ENVIRONMENT: &[&str] = &[
    "CLOUDFLARE_API_KEY",
    "CLOUDFLARE_EMAIL",
    "CF_API_TOKEN",
    "CF_API_BASE_URL",
    "CF_API_KEY",
    "CF_API_EMAIL",
    "CF_ACCOUNT_ID",
    "CF_EMAIL",
    "CLOUDFLARE_BASE_URL",
    "CLOUDFLARE_API_USER_SERVICE_KEY",
    "CLOUDFLARE_COMPLIANCE_REGION",
    "CLOUDFLARE_ZONE_ID",
    "CLOUDFLARE_ACCESS_CLIENT_ID",
    "CLOUDFLARE_ACCESS_CLIENT_SECRET",
];

/// Complete secret-safe launch plan except for the redacted token wrapper.
#[derive(Clone, Debug)]
pub struct CfLaunch {
    /// Canonical JavaScript entry declared by the project-local `cf` package.
    pub executable: PathBuf,
    /// Project `node_modules/.bin`, prepended to the child PATH.
    tool_directory: PathBuf,
    /// Child working directory.
    pub cwd: PathBuf,
    /// Opaque Cf argv passed byte-for-byte.
    pub arguments: Vec<OsString>,
    /// Selected API base URL.
    pub api_base_url: String,
    /// Selected open-compute instance identity.
    pub instance_id: InstanceId,
    /// Selected target kind for summaries.
    pub target_kind: &'static str,
    /// Selected target or instance name for summaries.
    pub target_name: String,
    /// Detected project-local Cf version.
    pub cf_version: String,
    /// Exact Cf version certified by the selected target.
    pub certified_cf_version: String,
    token: SecretString,
}

impl CfLaunch {
    /// Replace the current Unix process with Cf, or run and propagate exit status on Windows.
    pub fn exec(self, diagnostic: &mut impl Write) -> Result<ExitCode, PlatformError> {
        writeln!(
            diagnostic,
            "CF_TARGET kind={} name={} origin={} instance_id={} cf={} certified_cf={}",
            self.target_kind,
            self.target_name,
            origin(&self.api_base_url),
            self.instance_id,
            self.cf_version,
            self.certified_cf_version
        )
        .map_err(|_| cf_invalid("failed to write the Cf target summary"))?;
        #[cfg(unix)]
        {
            let mut command = Command::new("node");
            command
                .arg(&self.executable)
                .current_dir(&self.cwd)
                .args(&self.arguments);
            apply_child_environment(&mut command, &self)?;
            let error = command.exec();
            let _ = error;
            Err(cf_invalid(
                "failed to replace the current process with project-local Cf",
            ))
        }
        #[cfg(windows)]
        {
            let node = resolve_windows_node()?;
            let mut spec = open_compute_host::SpawnSpec::new(node, &self.cwd);
            spec.arg(&self.executable).args(&self.arguments);
            apply_windows_child_environment(&mut spec, &self)?;
            spec.stdin(clone_std_handle(std::os::windows::io::AsHandle::as_handle(
                &std::io::stdin(),
            )));
            spec.stdout(clone_std_handle(std::os::windows::io::AsHandle::as_handle(
                &std::io::stdout(),
            )));
            spec.stderr(clone_std_handle(std::os::windows::io::AsHandle::as_handle(
                &std::io::stderr(),
            )));
            // Run inside a kill-on-close Job Object so terminating ocd cf reaps node cf.
            let mut tree = open_compute_host::ChildTree::spawn(spec)
                .map_err(|_| cf_invalid("failed to start project-local Cf"))?;
            let code = loop {
                if let Some(done) = tree
                    .wait(std::time::Duration::from_secs(60))
                    .map_err(|_| cf_invalid("failed to wait for project-local Cf"))?
                {
                    break done
                        .code
                        .map_or(1u8, |value| u8::try_from(value).unwrap_or(1));
                }
            };
            Ok(ExitCode::from(code))
        }
    }

    #[cfg(all(test, unix))]
    fn child_command(&self) -> Command {
        let mut command = Command::new("node");
        command
            .arg(&self.executable)
            .current_dir(&self.cwd)
            .args(&self.arguments);
        apply_child_environment(&mut command, self).unwrap();
        command
    }
}

/// Resolve the execution target, certified pin, and exact project-local command.
pub async fn prepare_cf_launch(
    target: Option<&TargetName>,
    config: Option<&Path>,
    instance: Option<&InstanceSelector>,
    project: Option<&Path>,
    arguments: &[OsString],
    startup_cwd: &Path,
    instances: &InstanceRegistry,
    scope: ServiceScope,
    targets: &TargetRegistry,
    http: &dyn TargetHttp,
    runtime_root: Option<&Path>,
    diagnostic: &mut impl Write,
) -> Result<CfLaunch, PlatformError> {
    if arguments.is_empty() {
        return Err(cf_invalid("ocd cf requires a Cf command or flag"));
    }
    if target.is_some() && (config.is_some() || instance.is_some()) {
        return Err(cf_invalid(
            "--target, --instance, and --config are mutually exclusive for ocd cf",
        ));
    }
    let cwd = resolve_project_directory(project, startup_cwd)?;
    crate::cf_project::preflight(&cwd, arguments, diagnostic)?;
    let (executable, tool_directory) = resolve_project_cf(&cwd)?;
    let detected_version = detect_cf_version(&executable, &cwd)?;
    let execution = match target {
        Some(name) => remote_execution(name, targets)?,
        None => local_execution(
            config,
            instance,
            startup_cwd,
            instances,
            scope,
            runtime_root,
            diagnostic,
        )?,
    };
    let capabilities =
        fetch_capabilities_at(http, &execution.api_base_url, &execution.token).await?;
    if let Some(difference) = cf_version_difference(&detected_version, &capabilities.cf_version) {
        let _ = writeln!(
            diagnostic,
            "CF_VERSION_WARNING path={} detected={} certified={} difference={difference}",
            executable.display(),
            detected_version,
            capabilities.cf_version
        );
    }
    Ok(CfLaunch {
        executable,
        tool_directory,
        cwd,
        arguments: arguments.to_vec(),
        api_base_url: execution.api_base_url,
        instance_id: execution.instance_id,
        target_kind: execution.kind,
        target_name: execution.name,
        cf_version: detected_version,
        certified_cf_version: capabilities.cf_version,
        token: execution.token,
    })
}

struct ExecutionTarget {
    api_base_url: String,
    instance_id: InstanceId,
    token: SecretString,
    kind: &'static str,
    name: String,
}

fn remote_execution(
    name: &TargetName,
    registry: &TargetRegistry,
) -> Result<ExecutionTarget, PlatformError> {
    let record = registry.get(name)?;
    let token = read_target_token(&record.token_file)?;
    Ok(ExecutionTarget {
        api_base_url: record.api_base_url.to_string(),
        instance_id: record.instance_id,
        token,
        kind: "target",
        name: record.name.to_string(),
    })
}

fn local_execution(
    config: Option<&Path>,
    instance: Option<&InstanceSelector>,
    startup_cwd: &Path,
    registry: &InstanceRegistry,
    scope: ServiceScope,
    runtime_root: Option<&Path>,
    diagnostic: &mut impl Write,
) -> Result<ExecutionTarget, PlatformError> {
    let record =
        match resolve_online_instance(config, instance, startup_cwd, registry, scope, runtime_root)
        {
            Ok(record) => record,
            Err(error) if error.code() == ErrorCode::InstanceAmbiguous => {
                let candidates = running_instances(registry, scope, runtime_root)?
                    .into_iter()
                    .map(|record| record.instance_id)
                    .collect::<Vec<_>>()
                    .join(",");
                writeln!(diagnostic, "CF_INSTANCE_CANDIDATES {candidates}")
                    .map_err(|_| cf_invalid("failed to write Cf instance diagnostics"))?;
                return Err(error);
            }
            Err(error) if error.code() == ErrorCode::InstanceNotFound => {
                return Err(PlatformError::new(
                    ErrorCode::InstanceNotFound,
                    "no local instance is available; start one or pass --target",
                ));
            }
            Err(error)
                if config.is_none()
                    && instance.is_none()
                    && error.code() == ErrorCode::ConfigPathInvalid =>
            {
                writeln!(
                    diagnostic,
                    "CF_HINT no local instance is available; start one or pass --target"
                )
                .map_err(|_| cf_invalid("failed to write Cf instance diagnostics"))?;
                return Err(error);
            }
            Err(error) => return Err(error),
        };
    let id = record.instance_id()?;
    let runtime = runtime_dir_for(record.service_scope, &id, runtime_root)?;
    let descriptor = probe_status(&runtime)?.ok_or_else(|| {
        PlatformError::new(
            ErrorCode::InstanceNotFound,
            "selected local instance is not running; start it or pass --target",
        )
    })?;
    validate_descriptor(&descriptor, &record)?;
    let loaded = load_platform_config_for_scope_from(
        record.config_path(),
        startup_cwd,
        record.service_scope,
    )?;
    let token = crate::auth::resolve_bearer_auth_for_scope_with_env(
        &loaded.config.auth.deployer_auth,
        record.service_scope,
        &loaded.env,
    )?;
    let server = registry.server_config(record.service_scope)?;
    Ok(ExecutionTarget {
        api_base_url: instance_api_base_url(&descriptor, server.admin_bind.is_some())?,
        instance_id: descriptor.instance_id.parse()?,
        token,
        kind: "instance",
        name: record.instance_id,
    })
}

fn validate_descriptor(
    descriptor: &GenerationDescriptor,
    record: &InstanceRecord,
) -> Result<(), PlatformError> {
    if descriptor.schema_version != CONTROL_SCHEMA_VERSION
        || descriptor.instance_id != record.instance_id
        || descriptor.canonical_config_path != record.canonical_config_path
        || descriptor.service_scope != record.service_scope
        || descriptor.readiness != "ready"
    {
        return Err(PlatformError::new(
            ErrorCode::PlatformUnavailable,
            "selected instance descriptor is not the expected ready generation",
        ));
    }
    Ok(())
}

fn instance_api_base_url(
    descriptor: &GenerationDescriptor,
    distinct_admin_listener: bool,
) -> Result<String, PlatformError> {
    let listener = if distinct_admin_listener {
        descriptor.admin_listener.as_deref()
    } else {
        descriptor.public_listener.as_deref()
    }
    .ok_or_else(|| {
        PlatformError::new(
            ErrorCode::PlatformUnavailable,
            "selected instance does not advertise an admin listener",
        )
    })?;
    let address: SocketAddr = listener.parse().map_err(|_| {
        PlatformError::new(
            ErrorCode::InstanceRegistryInvalid,
            "selected instance advertises an invalid listener",
        )
    })?;
    let loopback = if address.ip().is_unspecified() {
        match address.ip() {
            IpAddr::V4(_) => SocketAddr::from(([127, 0, 0, 1], address.port())),
            IpAddr::V6(_) => SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], address.port())),
        }
    } else {
        address
    };
    Ok(format!("http://{loopback}/client/v4"))
}

fn resolve_project_directory(
    project: Option<&Path>,
    startup_cwd: &Path,
) -> Result<PathBuf, PlatformError> {
    let candidate = project.map_or_else(
        || startup_cwd.to_path_buf(),
        |value| {
            if value.is_absolute() {
                value.to_path_buf()
            } else {
                startup_cwd.join(value)
            }
        },
    );
    let canonical = crate::config_load::canonicalize_path(&candidate)
        .map_err(|_| cf_invalid("Cf project directory could not be canonicalized"))?;
    if !canonical.is_dir() {
        return Err(cf_invalid("Cf project path must be a directory"));
    }
    Ok(canonical)
}

/// Find the nearest `node_modules/cf` and resolve the JavaScript entry its `bin` declares.
///
/// `node_modules/.bin/cf` can be a POSIX shell shim, so node never runs it directly.
fn resolve_project_cf(project: &Path) -> Result<(PathBuf, PathBuf), PlatformError> {
    let mut directory = project.to_path_buf();
    let device = dir_volume_id(&directory, "Cf project directory could not be inspected")?;
    loop {
        let modules = directory.join("node_modules");
        let manifest = modules.join("cf/package.json");
        match fs::metadata(&manifest) {
            Ok(meta) => {
                if !meta.is_file() || meta.len() > MAX_CF_MANIFEST_BYTES {
                    return Err(cf_invalid("project-local Cf package.json is invalid"));
                }
                return Ok((cf_package_entry(&modules.join("cf"))?, modules.join(".bin")));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                return Err(cf_invalid("project-local Cf could not be inspected"));
            }
        }
        let Some(parent) = directory.parent() else {
            break;
        };
        let parent_device = dir_volume_id(parent, "Cf parent directory could not be inspected")?;
        if parent_device != device || parent == directory {
            break;
        }
        directory = parent.to_path_buf();
    }
    Err(cf_invalid(
        "project-local Cf is missing; install Cf in the project",
    ))
}

fn dir_volume_id(path: &Path, message: &'static str) -> Result<u64, PlatformError> {
    #[cfg(unix)]
    {
        fs::metadata(path)
            .map(|meta| meta.dev())
            .map_err(|_| cf_invalid(message))
    }
    #[cfg(windows)]
    {
        let dir = open_compute_host::open_dir_nofollow(path).map_err(|_| cf_invalid(message))?;
        open_compute_host::file_identity(&dir)
            .map(|(vol, _)| vol)
            .map_err(|_| cf_invalid(message))
    }
}

const MAX_CF_MANIFEST_BYTES: u64 = 1024 * 1024;

/// Resolve `bin` (a string or the `cf` key) to a regular file inside the package.
fn cf_package_entry(package: &Path) -> Result<PathBuf, PlatformError> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Bin {
        Single(String),
        Named(std::collections::BTreeMap<String, String>),
    }
    #[derive(serde::Deserialize)]
    struct Manifest {
        name: String,
        bin: Bin,
    }
    let invalid = || cf_invalid("project-local Cf package.json does not declare a cf entry");
    let bytes = fs::read(package.join("package.json")).map_err(|_| invalid())?;
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let relative = match manifest.bin {
        Bin::Single(path) => path,
        Bin::Named(mut entries) => entries.remove("cf").ok_or_else(invalid)?,
    };
    if manifest.name != "cf" || Path::new(&relative).is_absolute() {
        return Err(invalid());
    }
    let root = crate::config_load::canonicalize_path(package)
        .map_err(|_| cf_invalid("project-local Cf package could not be inspected"))?;
    let entry = crate::config_load::canonicalize_path(&root.join(&relative))
        .map_err(|_| cf_invalid("project-local Cf entry is missing"))?;
    if !entry.starts_with(&root) {
        return Err(cf_invalid("project-local Cf entry escapes its package"));
    }
    if !fs::metadata(&entry).is_ok_and(|meta| meta.is_file()) {
        return Err(cf_invalid("project-local Cf entry is not a regular file"));
    }
    Ok(entry)
}

fn cf_version_difference(detected: &str, certified: &str) -> Option<&'static str> {
    let (Ok(detected), Ok(certified)) = (
        semver::Version::parse(detected),
        semver::Version::parse(certified),
    ) else {
        return Some("unparsed");
    };
    if detected == certified {
        return None;
    }
    if !detected.pre.is_empty() {
        return Some("prerelease");
    }
    match detected.cmp_precedence(&certified) {
        std::cmp::Ordering::Less => Some("older"),
        std::cmp::Ordering::Greater => Some("newer"),
        std::cmp::Ordering::Equal => Some("build_metadata"),
    }
}

fn detect_cf_version(executable: &Path, cwd: &Path) -> Result<String, PlatformError> {
    let node = Command::new("node")
        .arg("--version")
        .output()
        .map_err(|_| cf_invalid("Node.js 22.19 or later is required; install Node explicitly"))?;
    let node_version = std::str::from_utf8(&node.stdout)
        .ok()
        .and_then(|s| semver::Version::parse(s.trim().trim_start_matches('v')).ok());
    if !node.status.success() || node_version.is_none_or(|v| v < semver::Version::new(22, 19, 0)) {
        return Err(cf_invalid("Node.js 22.19 or later is required"));
    }
    let mut command = Command::new("node");
    command.arg(executable).current_dir(cwd).arg("--version");
    clear_conflicting_environment(&mut command);
    command
        .env("CF_SEND_TELEMETRY", "false")
        .env("DO_NOT_TRACK", "1");
    let output = command
        .output()
        .map_err(|_| cf_invalid("project-local Cf version check could not start"))?;
    if !output.status.success() {
        return Err(cf_invalid(
            "project-local Cf version check did not exit cleanly",
        ));
    }
    let version = std::str::from_utf8(&output.stdout)
        .map_err(|_| cf_invalid("project-local Cf version is not UTF-8"))?
        .split_whitespace()
        .map(|part| part.trim_start_matches('v'))
        .find(|part| semver::Version::parse(part).is_ok())
        .ok_or_else(|| cf_invalid("project-local cf returned an invalid version"))?;
    if version.len() > 128 {
        return Err(cf_invalid("project-local Cf returned an invalid version"));
    }
    Ok(version.to_owned())
}

#[cfg(unix)]
fn apply_child_environment(command: &mut Command, launch: &CfLaunch) -> Result<(), PlatformError> {
    let mut paths = vec![launch.tool_directory.clone()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    command.env(
        "PATH",
        std::env::join_paths(paths)
            .map_err(|_| cf_invalid("project tool directory cannot be added to PATH"))?,
    );
    clear_conflicting_environment(command);
    command
        .env("CLOUDFLARE_API_BASE_URL", &launch.api_base_url)
        .env("CLOUDFLARE_API_TOKEN", launch.token.expose())
        .env("CLOUDFLARE_ACCOUNT_ID", launch.instance_id.as_str())
        .env("WRANGLER_LOG_SANITIZE", "true")
        .env("CF_SEND_TELEMETRY", "false")
        .env("DO_NOT_TRACK", "1");
    Ok(())
}

#[cfg(windows)]
fn resolve_windows_node() -> Result<PathBuf, PlatformError> {
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path_var) {
        if !dir.is_absolute() {
            continue;
        }
        for candidate in ["node.exe", "node"] {
            let full = dir.join(candidate);
            if full.is_file() {
                return Ok(full);
            }
        }
    }
    Err(cf_invalid(
        "Node.js 22.19 or later is required; install Node explicitly",
    ))
}

#[cfg(windows)]
fn clone_std_handle(
    handle: std::os::windows::io::BorrowedHandle<'_>,
) -> open_compute_host::ChildStdio {
    handle
        .try_clone_to_owned()
        .map_or(open_compute_host::ChildStdio::Null, |owned| {
            open_compute_host::ChildStdio::File(fs::File::from(owned))
        })
}

#[cfg(windows)]
fn apply_windows_child_environment(
    spec: &mut open_compute_host::SpawnSpec,
    launch: &CfLaunch,
) -> Result<(), PlatformError> {
    let is_filtered = |key: &std::ffi::OsStr| {
        key.to_str().is_some_and(|name| {
            name.eq_ignore_ascii_case("PATH")
                || name.eq_ignore_ascii_case("CLOUDFLARE_API_BASE_URL")
                || name.eq_ignore_ascii_case("CLOUDFLARE_API_TOKEN")
                || name.eq_ignore_ascii_case("CLOUDFLARE_ACCOUNT_ID")
                || REMOVED_ENVIRONMENT
                    .iter()
                    .any(|removed| name.eq_ignore_ascii_case(removed))
        })
    };
    for (key, value) in std::env::vars_os() {
        if !is_filtered(&key) {
            spec.env(key, value);
        }
    }
    let mut paths = vec![launch.tool_directory.clone()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    spec.env(
        "PATH",
        std::env::join_paths(paths)
            .map_err(|_| cf_invalid("project tool directory cannot be added to PATH"))?,
    );
    spec.env("CLOUDFLARE_API_BASE_URL", &launch.api_base_url)
        .env("CLOUDFLARE_API_TOKEN", launch.token.expose())
        .env("CLOUDFLARE_ACCOUNT_ID", launch.instance_id.as_str())
        .env("WRANGLER_LOG_SANITIZE", "true")
        .env("CF_SEND_TELEMETRY", "false")
        .env("DO_NOT_TRACK", "1");
    Ok(())
}

fn clear_conflicting_environment(command: &mut Command) {
    command.env_remove("CLOUDFLARE_API_BASE_URL");
    command.env_remove("CLOUDFLARE_API_TOKEN");
    command.env_remove("CLOUDFLARE_ACCOUNT_ID");
    for name in REMOVED_ENVIRONMENT {
        command.env_remove(name);
    }
}

fn origin(api_base_url: &str) -> &str {
    api_base_url
        .strip_suffix("/client/v4")
        .unwrap_or(api_base_url)
}

fn cf_invalid(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::CfInvalid, message)
}

#[cfg(all(test, unix))]
#[path = "cf_launcher_tests.rs"]
mod tests;
