//! Static local-extension manifest and file loading.

use open_compute_core::{
    ErrorCode, InstanceId, LocalExtensionConfig, PlatformError, PrivateHttpServiceConfig,
    VersionId, WorkerId,
};
use open_compute_runtime::{VerifiedLaunchImage, open_host_directory};
#[cfg(unix)]
use rustix::fd::OwnedFd;
#[cfg(unix)]
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::net::{IpAddr, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_FACADE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EXECUTABLE_BYTES: u64 = 256 * 1024 * 1024;
const EXTENSION_RELEASE_V1_DOMAIN: &[u8] = b"open-compute/extension-release/v1\0";
#[cfg(windows)]
const PE_MACHINE_AMD64: u16 = 0x8664;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    worker: Worker,
    native: Native,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Worker {
    main: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Native {
    #[serde(default)]
    executable: Option<PathBuf>,
    #[serde(default)]
    targets: Option<BTreeMap<String, NativeTarget>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeTarget {
    executable: PathBuf,
    sha256: String,
}

#[cfg(unix)]
struct ExtensionRoot(OwnedFd);

#[cfg(windows)]
struct ExtensionRoot {
    path: PathBuf,
    _handle: File,
}

/// One extension opened from the exact files validated at startup.
#[derive(Debug)]
pub(crate) struct LoadedLocalExtension {
    pub(crate) main_module: String,
    pub(crate) facade: Arc<[u8]>,
    pub(crate) executable: Arc<VerifiedLaunchImage>,
    pub(crate) policy_revision: String,
}

/// Current startup's securely opened local extensions.
#[derive(Debug)]
pub(crate) struct LocalExtensionRegistry {
    entries: BTreeMap<String, LoadedLocalExtension>,
    private_services: BTreeMap<String, PrivateHttpTarget>,
}

#[derive(Clone)]
pub(crate) struct PrivateHttpTarget {
    pub(crate) base_url: String,
    pub(crate) methods: BTreeSet<String>,
    pub(crate) path_prefixes: Vec<String>,
    pub(crate) credential: Option<(reqwest::header::HeaderName, reqwest::header::HeaderValue)>,
    pub(crate) policy_revision: String,
    pub(crate) grants: Vec<open_compute_core::PrivateHttpGrant>,
    pub(crate) client: reqwest::Client,
}

impl std::fmt::Debug for PrivateHttpTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PrivateHttpTarget")
            .field("policy_revision", &self.policy_revision)
            .finish_non_exhaustive()
    }
}

impl LocalExtensionRegistry {
    pub(crate) fn empty() -> Self {
        Self {
            entries: BTreeMap::new(),
            private_services: BTreeMap::new(),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn load(
        configs: &BTreeMap<String, LocalExtensionConfig>,
        private_services: &BTreeMap<String, PrivateHttpServiceConfig>,
    ) -> Result<Self, PlatformError> {
        Self::load_with_env(
            configs,
            private_services,
            &crate::config_load::InstanceEnv::empty(),
        )
    }

    pub(crate) fn load_with_env(
        configs: &BTreeMap<String, LocalExtensionConfig>,
        private_services: &BTreeMap<String, PrivateHttpServiceConfig>,
        env: &crate::config_load::InstanceEnv,
    ) -> Result<Self, PlatformError> {
        let entries = configs
            .iter()
            .map(|(name, config)| load_one(config).map(|extension| (name.clone(), extension)))
            .collect::<Result<_, _>>()?;
        let private_services = private_services
            .iter()
            .map(|(name, config)| {
                load_private_http(config, env).map(|target| (name.clone(), target))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            entries,
            private_services,
        })
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.entries.contains_key(name) || self.private_services.contains_key(name)
    }

    pub(crate) fn get(&self, name: &str) -> Option<&LoadedLocalExtension> {
        self.entries.get(name)
    }

    pub(crate) fn service_target(
        &self,
        name: &str,
        account_id: InstanceId,
        worker_id: WorkerId,
        version_id: Option<VersionId>,
        entrypoint: Option<&str>,
    ) -> Option<open_compute_storage::services::ServiceTarget> {
        if let Some(extension) = self.entries.get(name) {
            return Some(open_compute_storage::services::ServiceTarget::Extension {
                name: name.to_owned(),
                policy_revision: extension.policy_revision.clone(),
            });
        }
        self.private_http(name, account_id, worker_id, version_id, entrypoint)
            .map(
                |target| open_compute_storage::services::ServiceTarget::Extension {
                    name: name.to_owned(),
                    policy_revision: target.policy_revision.clone(),
                },
            )
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.entries
            .keys()
            .chain(self.private_services.keys())
            .map(String::as_str)
    }

    pub(crate) fn native_names(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    pub(crate) fn private_http(
        &self,
        name: &str,
        account_id: InstanceId,
        worker_id: WorkerId,
        version_id: Option<VersionId>,
        entrypoint: Option<&str>,
    ) -> Option<&PrivateHttpTarget> {
        let target = self.private_services.get(name)?;
        target
            .grants
            .iter()
            .any(|grant| {
                grant.account_id == account_id
                    && grant.worker_id == worker_id
                    && match (version_id, grant.version_id) {
                        (Some(actual), Some(expected)) => actual == expected,
                        (_, None) | (None, Some(_)) => true,
                    }
                    && grant.entrypoint.as_deref() == entrypoint
            })
            .then_some(target)
    }

    pub(crate) fn private_http_by_name(&self, name: &str) -> Option<&PrivateHttpTarget> {
        self.private_services.get(name)
    }
}

fn load_private_http(
    config: &PrivateHttpServiceConfig,
    env: &crate::config_load::InstanceEnv,
) -> Result<PrivateHttpTarget, PlatformError> {
    let address = (config.host.as_str(), config.port)
        .to_socket_addrs()
        .map_err(|_| invalid_private_http())?
        .find(|address| private_address(address.ip()))
        .ok_or_else(invalid_private_http)?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .resolve(&config.host, address)
        .build()
        .map_err(|_| invalid_private_http())?;
    let credential = match (&config.credential_header, &config.credential) {
        (Some(name), Some(value)) => {
            let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| invalid_private_http())?;
            let secret = crate::auth::resolve_admin_auth_with_env(value, env)?;
            crate::operator_log::register_secret(&secret);
            let mut value = reqwest::header::HeaderValue::from_str(secret.expose())
                .map_err(|_| invalid_private_http())?;
            value.set_sensitive(true);
            Some((name, value))
        }
        (None, None) => None,
        _ => return Err(invalid_private_http()),
    };
    let policy_revision = hex::encode(Sha256::digest(
        serde_json::to_vec(config).map_err(|_| invalid_private_http())?,
    ));
    let host = match config.host.parse::<IpAddr>() {
        Ok(IpAddr::V6(value)) => format!("[{value}]"),
        _ => config.host.clone(),
    };
    Ok(PrivateHttpTarget {
        base_url: format!("{}://{}:{}", config.scheme, host, config.port),
        methods: config.methods.clone(),
        path_prefixes: config.path_prefixes.clone(),
        credential,
        policy_revision,
        grants: config.allow.clone(),
        client,
    })
}

fn private_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(value) => value.is_private() || value.is_loopback() || value.is_link_local(),
        IpAddr::V6(value) => {
            value.is_loopback() || value.is_unique_local() || value.is_unicast_link_local()
        }
    }
}

fn invalid_private_http() -> PlatformError {
    PlatformError::new(
        ErrorCode::ConfigInvalid,
        "private HTTP Service target could not be pinned safely",
    )
}

fn load_one(config: &LocalExtensionConfig) -> Result<LoadedLocalExtension, PlatformError> {
    let root = open_extension_root(&config.path)?;
    let manifest = read_bounded(
        open_file(&root, Path::new("extension.toml"))?,
        MAX_MANIFEST_BYTES,
    )?;
    let manifest = std::str::from_utf8(&manifest).map_err(|_| invalid())?;
    let manifest: Manifest = toml::from_str(manifest).map_err(|_| invalid())?;
    let entry_path = validate_relative_path(&manifest.worker.main)?;
    let facade = read_bounded(open_file(&root, &manifest.worker.main)?, MAX_FACADE_BYTES)?;
    std::str::from_utf8(&facade).map_err(|_| invalid())?;

    match (manifest.native.executable, manifest.native.targets) {
        (Some(executable_path), None) => {
            let _ = validate_relative_path(&executable_path)?;
            let executable = open_verified_executable(&root, &executable_path)?;
            let executable_sha256 = sha256_file(&executable)?;
            let policy_revision = hex::encode(Sha256::digest(
                [
                    manifest.worker.main.to_string_lossy().as_bytes(),
                    facade.as_slice(),
                    executable_sha256.as_bytes(),
                ]
                .concat(),
            ));
            Ok(LoadedLocalExtension {
                main_module: entry_path,
                facade: facade.into(),
                executable: Arc::new(VerifiedLaunchImage::from_verified_file(executable)),
                policy_revision,
            })
        }
        (None, Some(targets)) => load_multi_platform(&root, &entry_path, facade, &targets),
        _ => Err(invalid()),
    }
}

fn load_multi_platform(
    root: &ExtensionRoot,
    entry_path: &str,
    facade: Vec<u8>,
    targets: &BTreeMap<String, NativeTarget>,
) -> Result<LoadedLocalExtension, PlatformError> {
    if targets.is_empty() {
        return Err(invalid());
    }
    let host_target = host_target_key().ok_or_else(invalid)?;
    let mut seen_keys = BTreeSet::new();
    let mut seen_paths = BTreeSet::new();
    seen_paths.insert(entry_path.to_ascii_lowercase());

    let mut parsed_targets = Vec::with_capacity(targets.len());
    let mut host_executable = None;

    for (key, target) in targets {
        if key.is_empty()
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(invalid());
        }
        if !seen_keys.insert(key.to_ascii_lowercase()) {
            return Err(invalid());
        }
        let target_path = validate_relative_path(&target.executable)?;
        if !seen_paths.insert(target_path.to_ascii_lowercase()) {
            return Err(invalid());
        }
        let expected_sha256 = parse_sha256_lower_hex(&target.sha256)?;
        let is_host = key == host_target;
        let file = if is_host {
            open_verified_executable(root, &target.executable)?
        } else {
            open_verified_binary_file(root, &target.executable)?
        };
        let actual_sha256 = sha256_file_raw(&file)?;
        if actual_sha256 != expected_sha256 {
            return Err(invalid());
        }
        if is_host {
            host_executable = Some(file);
        }
        parsed_targets.push((key.as_str(), target_path, expected_sha256));
    }

    let executable = host_executable.ok_or_else(invalid)?;
    let entry_sha256: [u8; 32] = Sha256::digest(&facade).into();
    let policy_revision = multi_platform_revision_v1(entry_path, &entry_sha256, &parsed_targets)?;
    Ok(LoadedLocalExtension {
        main_module: entry_path.to_owned(),
        facade: facade.into(),
        executable: Arc::new(VerifiedLaunchImage::from_verified_file(executable)),
        policy_revision,
    })
}

fn multi_platform_revision_v1(
    entry_path: &str,
    entry_sha256: &[u8; 32],
    sorted_targets: &[(&str, String, [u8; 32])],
) -> Result<String, PlatformError> {
    let mut hasher = Sha256::new();
    hasher.update(EXTENSION_RELEASE_V1_DOMAIN);
    hasher.update(
        u32::try_from(entry_path.len())
            .map_err(|_| invalid())?
            .to_be_bytes(),
    );
    hasher.update(entry_path.as_bytes());
    hasher.update(entry_sha256);
    hasher.update(
        u32::try_from(sorted_targets.len())
            .map_err(|_| invalid())?
            .to_be_bytes(),
    );
    for (key, path, sha256) in sorted_targets {
        hasher.update(
            u32::try_from(key.len())
                .map_err(|_| invalid())?
                .to_be_bytes(),
        );
        hasher.update(key.as_bytes());
        hasher.update(
            u32::try_from(path.len())
                .map_err(|_| invalid())?
                .to_be_bytes(),
        );
        hasher.update(path.as_bytes());
        hasher.update(sha256);
    }
    Ok(hex::encode(hasher.finalize()))
}

const fn host_target_key() -> Option<&'static str> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("linux-x64")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("linux-arm64")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("darwin-x64")
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("darwin-arm64")
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("windows-x64")
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        Some("windows-arm64")
    } else {
        None
    }
}

fn parse_sha256_lower_hex(value: &str) -> Result<[u8; 32], PlatformError> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(invalid());
    }
    let mut output = [0u8; 32];
    hex::decode_to_slice(value, &mut output).map_err(|_| invalid())?;
    Ok(output)
}

fn validate_relative_path(path: &Path) -> Result<String, PlatformError> {
    let raw = path.to_str().ok_or_else(invalid)?;
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.contains('\\')
        || raw.contains(':')
        || raw.bytes().any(|byte| byte.is_ascii_control())
    {
        return Err(invalid());
    }
    let mut segments = Vec::new();
    for segment in raw.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.ends_with('.')
            || segment.ends_with(' ')
            || is_windows_reserved_name(segment)
        {
            return Err(invalid());
        }
        segments.push(segment);
    }
    if segments.is_empty() {
        return Err(invalid());
    }
    Ok(segments.join("/"))
}

fn is_windows_reserved_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn open_extension_root(path: &Path) -> Result<ExtensionRoot, PlatformError> {
    #[cfg(unix)]
    {
        let fd = open_host_directory(path).map_err(|_| invalid())?;
        Ok(ExtensionRoot(fd))
    }
    #[cfg(windows)]
    {
        if !path.is_absolute() {
            return Err(invalid());
        }
        check_no_reparse_chain(path)?;
        let handle = open_host_directory(path).map_err(|_| invalid())?;
        Ok(ExtensionRoot {
            path: path.to_owned(),
            _handle: handle,
        })
    }
}

fn open_verified_binary_file(root: &ExtensionRoot, relative: &Path) -> Result<File, PlatformError> {
    let file = open_file(root, relative)?;
    let metadata = file.metadata().map_err(|_| invalid())?;
    if !metadata.is_file() || metadata.len() > MAX_EXECUTABLE_BYTES {
        return Err(invalid());
    }
    Ok(file)
}

fn open_verified_executable(root: &ExtensionRoot, relative: &Path) -> Result<File, PlatformError> {
    let file = open_verified_binary_file(root, relative)?;
    #[cfg(unix)]
    {
        let mode = file.metadata().map_err(|_| invalid())?.permissions().mode();
        if mode & 0o100 == 0 || mode & 0o022 != 0 {
            return Err(invalid());
        }
    }
    #[cfg(windows)]
    {
        let full_path = root.path.join(relative);
        if !open_compute_host::is_private_permissions(&full_path).map_err(|_| invalid())? {
            return Err(invalid());
        }
        verify_windows_pe_amd64(&file)?;
    }
    Ok(file)
}

#[cfg(windows)]
fn verify_windows_pe_amd64(file: &File) -> Result<(), PlatformError> {
    let mut reader = file.try_clone().map_err(|_| invalid())?;
    let mut dos_header = [0u8; 64];
    reader.seek(SeekFrom::Start(0)).map_err(|_| invalid())?;
    reader.read_exact(&mut dos_header).map_err(|_| invalid())?;
    if &dos_header[..2] != b"MZ" {
        return Err(invalid());
    }
    let pe_offset = u64::from(u32::from_le_bytes([
        dos_header[60],
        dos_header[61],
        dos_header[62],
        dos_header[63],
    ]));
    if pe_offset < 64 {
        return Err(invalid());
    }
    let mut pe_header = [0u8; 6];
    reader
        .seek(SeekFrom::Start(pe_offset))
        .map_err(|_| invalid())?;
    reader.read_exact(&mut pe_header).map_err(|_| invalid())?;
    let machine = u16::from_le_bytes([pe_header[4], pe_header[5]]);
    if &pe_header[..4] != b"PE\0\0" || machine != PE_MACHINE_AMD64 {
        return Err(invalid());
    }
    reader.seek(SeekFrom::Start(0)).map_err(|_| invalid())?;
    Ok(())
}

fn sha256_file(file: &File) -> Result<String, PlatformError> {
    Ok(hex::encode(sha256_file_raw(file)?))
}

fn sha256_file_raw(file: &File) -> Result<[u8; 32], PlatformError> {
    let mut file = file.try_clone().map_err(|_| invalid())?;
    file.seek(SeekFrom::Start(0)).map_err(|_| invalid())?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let amount = file.read(&mut buffer).map_err(|_| invalid())?;
        if amount == 0 {
            return Ok(hasher.finalize().into());
        }
        hasher.update(&buffer[..amount]);
    }
}

#[cfg(unix)]
fn open_file(root: &ExtensionRoot, relative: &Path) -> Result<File, PlatformError> {
    let mut components = relative.components().peekable();
    let mut parent = root.0.try_clone().map_err(|_| invalid())?;
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(invalid());
        };
        if components.peek().is_some() {
            parent = rustix::fs::openat(
                &parent,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| invalid())?;
        } else {
            let fd = rustix::fs::openat(
                &parent,
                name,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .map_err(|_| invalid())?;
            let file = File::from(fd);
            if !file.metadata().map_err(|_| invalid())?.is_file() {
                return Err(invalid());
            }
            return Ok(file);
        }
    }
    Err(invalid())
}

#[cfg(windows)]
fn open_file(root: &ExtensionRoot, relative: &Path) -> Result<File, PlatformError> {
    let mut current = root.path.clone();
    let mut saw_component = false;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(invalid());
        };
        saw_component = true;
        current.push(name);
        let meta = std::fs::symlink_metadata(&current).map_err(|_| invalid())?;
        if open_compute_host::is_reparse_point(&meta) {
            return Err(invalid());
        }
    }
    if !saw_component {
        return Err(invalid());
    }
    let file = open_compute_host::open_regular_nofollow(&current, false, false, false)
        .map_err(|_| invalid())?;
    let meta = file.metadata().map_err(|_| invalid())?;
    if !meta.is_file() || open_compute_host::is_reparse_point(&meta) {
        return Err(invalid());
    }
    Ok(file)
}

#[cfg(windows)]
fn check_no_reparse_chain(path: &Path) -> Result<(), PlatformError> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        if matches!(component, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        let meta = std::fs::symlink_metadata(&current).map_err(|_| invalid())?;
        if open_compute_host::is_reparse_point(&meta) {
            return Err(invalid());
        }
    }
    Ok(())
}

fn read_bounded(file: File, limit: u64) -> Result<Vec<u8>, PlatformError> {
    if file.metadata().map_err(|_| invalid())?.len() > limit {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| invalid())?;
    if bytes.len() as u64 > limit {
        return Err(invalid());
    }
    Ok(bytes)
}

fn invalid() -> PlatformError {
    PlatformError::new(
        ErrorCode::ConfigInvalid,
        "local extension manifest or files are invalid",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(unix)]
    #[test]
    fn extension_load_is_strict_bounded_and_nofollow() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("extension");
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("extension.toml"),
            "[worker]\nmain = 'facade.js'\n[native]\nexecutable = 'provider'\n",
        )
        .unwrap();
        fs::write(root.join("facade.js"), "export default {};").unwrap();
        fs::write(root.join("provider"), "provider").unwrap();
        let mut permissions = fs::metadata(root.join("provider")).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(root.join("provider"), permissions).unwrap();
        let config = LocalExtensionConfig { path: root.clone() };
        let loaded = load_one(&config).unwrap();
        assert_eq!(&*loaded.facade, b"export default {};");

        fs::write(root.join("facade.js"), [0xff]).unwrap();
        assert_eq!(
            load_one(&config).unwrap_err().code(),
            ErrorCode::ConfigInvalid
        );
        fs::write(root.join("facade.js"), "export default {};").unwrap();

        fs::OpenOptions::new()
            .write(true)
            .open(root.join("provider"))
            .unwrap()
            .set_len(MAX_EXECUTABLE_BYTES + 1)
            .unwrap();
        assert_eq!(
            load_one(&config).unwrap_err().code(),
            ErrorCode::ConfigInvalid
        );
        fs::write(root.join("provider"), "provider").unwrap();

        let mut permissions = fs::metadata(root.join("provider")).unwrap().permissions();
        permissions.set_mode(0o722);
        fs::set_permissions(root.join("provider"), permissions).unwrap();
        assert_eq!(
            load_one(&config).unwrap_err().code(),
            ErrorCode::ConfigInvalid
        );
        let mut permissions = fs::metadata(root.join("provider")).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(root.join("provider"), permissions).unwrap();

        fs::write(
            root.join("extension.toml"),
            "version = 1\n[worker]\nmain = 'facade.js'\n[native]\nexecutable = 'provider'\n",
        )
        .unwrap();
        assert_eq!(
            load_one(&config).unwrap_err().code(),
            ErrorCode::ConfigInvalid
        );

        fs::write(
            root.join("extension.toml"),
            "[worker]\nmain = '../facade.js'\n[native]\nexecutable = 'provider'\n",
        )
        .unwrap();
        assert_eq!(
            load_one(&config).unwrap_err().code(),
            ErrorCode::ConfigInvalid
        );

        fs::write(
            root.join("extension.toml"),
            "[worker]\nmain = 'facade.js'\n[native]\nexecutable = 'provider'\n",
        )
        .unwrap();
        fs::remove_file(root.join("facade.js")).unwrap();
        std::os::unix::fs::symlink(temporary.path().join("outside.js"), root.join("facade.js"))
            .unwrap();
        fs::write(temporary.path().join("outside.js"), "outside").unwrap();
        assert_eq!(
            load_one(&config).unwrap_err().code(),
            ErrorCode::ConfigInvalid
        );
    }

    #[test]
    fn private_http_target_is_pinned_and_grants_are_rechecked() {
        let account = InstanceId::generate();
        let worker = WorkerId::generate();
        let version = VersionId::generate();
        let config = PrivateHttpServiceConfig {
            scheme: "http".to_owned(),
            host: "::1".to_owned(),
            port: 8080,
            path_prefixes: vec!["/v1/".to_owned()],
            methods: ["GET".to_owned()].into_iter().collect(),
            credential_header: None,
            credential: None,
            allow: vec![open_compute_core::PrivateHttpGrant {
                account_id: account,
                worker_id: worker,
                version_id: Some(version),
                entrypoint: None,
            }],
        };
        let registry = LocalExtensionRegistry::load(
            &BTreeMap::new(),
            &BTreeMap::from([("inventory".to_owned(), config.clone())]),
        )
        .unwrap();
        let target = registry.private_http_by_name("inventory").unwrap();
        assert_eq!(target.base_url, "http://[::1]:8080");
        assert_eq!(target.policy_revision.len(), 64);
        assert!(format!("{target:?}").contains(&target.policy_revision));
        assert!(registry.contains("inventory"));
        assert_eq!(registry.names().collect::<Vec<_>>(), ["inventory"]);
        assert_eq!(registry.native_names().count(), 0);
        assert_eq!(
            registry
                .service_target("inventory", account, worker, Some(version), None)
                .unwrap(),
            open_compute_storage::services::ServiceTarget::Extension {
                name: "inventory".to_owned(),
                policy_revision: target.policy_revision.clone(),
            }
        );
        assert!(
            registry
                .private_http("inventory", account, worker, None, None)
                .is_some()
        );
        assert!(
            registry
                .private_http("inventory", account, worker, Some(version), None)
                .is_some()
        );
        assert!(
            registry
                .private_http(
                    "inventory",
                    account,
                    worker,
                    Some(VersionId::generate()),
                    None,
                )
                .is_none()
        );
        assert!(
            registry
                .private_http("missing", account, worker, Some(version), None)
                .is_none()
        );
        assert!(!private_address("203.0.113.10".parse().unwrap()));
        assert!(private_address("127.0.0.1".parse().unwrap()));
        assert!(private_address("169.254.1.1".parse().unwrap()));
        assert!(private_address("10.0.0.1".parse().unwrap()));
        assert!(private_address("fc00::1".parse().unwrap()));
        assert!(private_address("fe80::1".parse().unwrap()));

        let empty_env = crate::config_load::InstanceEnv::empty();
        let mut invalid = config.clone();
        invalid.host = "203.0.113.10".to_owned();
        assert_eq!(
            load_private_http(&invalid, &empty_env).unwrap_err().code(),
            ErrorCode::ConfigInvalid
        );
        invalid = config;
        invalid.credential_header = Some("x-api-key".to_owned());
        assert_eq!(
            load_private_http(&invalid, &empty_env).unwrap_err().code(),
            ErrorCode::ConfigInvalid
        );
        let temporary = tempfile::tempdir().unwrap();
        let secret = temporary.path().join("credential");
        fs::write(&secret, "operator-secret\n").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
        #[cfg(windows)]
        open_compute_host::set_private_file_permissions(&secret).unwrap();
        invalid.credential = Some(open_compute_core::SecretReference {
            env: None,
            file: Some(secret),
        });
        let credential = load_private_http(&invalid, &empty_env)
            .unwrap()
            .credential
            .unwrap();
        assert_eq!(credential.0, "x-api-key");
        assert!(credential.1.is_sensitive());
    }

    #[test]
    fn multi_platform_manifest_validation_and_revision_v1() {
        let entry_sha: [u8; 32] = Sha256::digest(b"export default {};").into();
        let bin_a = [0x11u8; 32];
        let bin_b = [0x22u8; 32];
        let rev_one = multi_platform_revision_v1(
            "facade.js",
            &entry_sha,
            &[
                ("linux-x64", "bin/linux/provider".to_owned(), bin_a),
                ("windows-x64", "bin/win/provider.exe".to_owned(), bin_b),
            ],
        )
        .unwrap();
        assert_eq!(rev_one.len(), 64);

        let mut expected = Sha256::new();
        expected.update(b"open-compute/extension-release/v1\0");
        expected.update(9u32.to_be_bytes());
        expected.update(b"facade.js");
        expected.update(entry_sha);
        expected.update(2u32.to_be_bytes());
        expected.update(9u32.to_be_bytes());
        expected.update(b"linux-x64");
        expected.update(18u32.to_be_bytes());
        expected.update(b"bin/linux/provider");
        expected.update(bin_a);
        expected.update(11u32.to_be_bytes());
        expected.update(b"windows-x64");
        expected.update(20u32.to_be_bytes());
        expected.update(b"bin/win/provider.exe");
        expected.update(bin_b);
        assert_eq!(rev_one, hex::encode(expected.finalize()));

        for bad in [
            "/abs/provider",
            "../provider",
            "./provider",
            "bin//provider",
            r"bin\provider",
            "C:provider",
            "CON",
            "dir/nul.exe",
            "dir/trailing.",
            "dir/trailing ",
        ] {
            assert!(
                validate_relative_path(Path::new(bad)).is_err(),
                "expected invalid path: {bad}"
            );
        }
        assert!(parse_sha256_lower_hex(&"A".repeat(64)).is_err());
        assert!(parse_sha256_lower_hex(&"a".repeat(63)).is_err());
        assert!(parse_sha256_lower_hex(&"a".repeat(64)).is_ok());

        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("ext");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("facade.js"), "export default {};").unwrap();
        let config = LocalExtensionConfig { path: root.clone() };
        // Both executable and targets rejected.
        fs::write(
            root.join("extension.toml"),
            format!(
                "[worker]\nmain = 'facade.js'\n[native]\nexecutable = 'p'\n[native.targets.linux-x64]\nexecutable = 'p'\nsha256 = '{}'\n",
                "a".repeat(64)
            ),
        )
        .unwrap();
        assert_eq!(
            load_one(&config).unwrap_err().code(),
            ErrorCode::ConfigInvalid
        );
        // Neither executable nor targets rejected.
        fs::write(
            root.join("extension.toml"),
            "[worker]\nmain = 'facade.js'\n[native]\n",
        )
        .unwrap();
        assert_eq!(
            load_one(&config).unwrap_err().code(),
            ErrorCode::ConfigInvalid
        );
    }
}

#[cfg(test)]
#[path = "local_extensions_tests.rs"]
mod coverage_tests;
