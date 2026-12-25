//! Daemon-owned creation of an instance's explicit config and fresh authority.

use super::*;
use open_compute_core::InstanceName;

/// Host paths and metadata used to render a local instance configuration.
pub(crate) struct LocalInstanceConfigPaths<'a> {
    /// Optional mutable instance display name.
    pub(crate) name: Option<&'a InstanceName>,
    /// Instance data directory.
    pub(crate) data_dir: &'a Path,
    /// Master encryption key file path.
    pub(crate) master_key_file: &'a Path,
    /// Deployer bearer token file path.
    pub(crate) deployer_secret: &'a Path,
    /// Read-only bearer token file path.
    pub(crate) read_only_secret: &'a Path,
    /// Local object storage directory.
    pub(crate) objects_dir: &'a Path,
    /// Whether the operator Dashboard surface is enabled.
    pub(crate) dashboard_enabled: bool,
}

/// Build and validate a local-storage `PlatformConfig` from the embedded template.
pub(crate) fn build_local_instance_config(
    paths: LocalInstanceConfigPaths<'_>,
) -> Result<PlatformConfig, PlatformError> {
    let mut config = PlatformConfig::parse_default_template_draft(DEFAULT_CONFIG)?;
    config.instance.name = paths.name.cloned();
    config.dashboard.enabled = paths.dashboard_enabled;
    config.data.path = paths.data_dir.to_owned();
    config.data.master_key_file = paths.master_key_file.to_owned();
    config.data.master_key_env = None;
    config.auth.deployer_auth = SecretReference {
        env: None,
        file: Some(paths.deployer_secret.to_owned()),
    };
    config.auth.read_only_auth = SecretReference {
        env: None,
        file: Some(paths.read_only_secret.to_owned()),
    };
    let ObjectStorageConfig::Local(local) = &mut config.object_storage else {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "embedded default config must use local object storage",
        ));
    };
    local.path = paths.objects_dir.to_owned();
    config.validate()?;
    Ok(config)
}

pub(crate) fn create_instance(
    ocd_root: &Path,
    scope: ServiceScope,
    config_path: &Path,
    data_dir: &Path,
    name: Option<&InstanceName>,
) -> Result<(), PlatformError> {
    if !config_path.is_absolute() || !data_dir.is_absolute() {
        return Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "instance setup requires absolute config and data paths",
        ));
    }
    let config_path = crate::instance_registry::normalize_real_path(config_path)?;
    let data_dir = crate::instance_registry::validate_instance_data_path(ocd_root, data_dir)?;
    let config_path = config_path.as_path();
    let data_dir = data_dir.as_path();
    refuse_existing(config_path, "configuration file")?;
    refuse_nonempty_data(data_dir)?;

    let parent = config_path.parent().ok_or_else(|| {
        PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "instance config has no parent",
        )
    })?;
    let keys = data_dir.join("keys");
    let objects = data_dir.join("objects");
    let deployer = keys.join("deployer.token");
    let read_only = keys.join("read-only.token");
    let master_key = keys.join("master.key");
    ensure_config_parent(parent, scope)?;
    ensure_dir_tree(data_dir, scope)?;
    ensure_dir_tree(&keys, scope)?;
    ensure_dir_tree(&objects, scope)?;

    let config = build_local_instance_config(LocalInstanceConfigPaths {
        name,
        data_dir,
        master_key_file: &master_key,
        deployer_secret: &deployer,
        read_only_secret: &read_only,
        objects_dir: &objects,
        dashboard_enabled: true,
    })?;
    let body = toml::to_string_pretty(&config).map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigInvalid,
            "failed to serialize instance config",
        )
    })?;

    let loaded =
        publish_instance_files(config_path, data_dir, &deployer, &read_only, &body, scope)?;

    // Bootstrap may have persisted authority even if it returns an error. Keep
    // config and data for operator recovery instead of deleting uncertain state.
    drop(PlatformStorage::bootstrap_with_hardening(
        &loaded.config.data,
        &loaded.config.hardening,
        &SystemClock,
    )?);
    Ok(())
}

fn publish_instance_files(
    config_path: &Path,
    data_dir: &Path,
    deployer: &Path,
    read_only: &Path,
    body: &str,
    scope: ServiceScope,
) -> Result<crate::config_load::LoadedConfig, PlatformError> {
    let mut published = Vec::new();
    let result = (|| {
        let deployer_token = random_token()?;
        let mut read_only_token = random_token()?;
        for _ in 0..8 {
            if read_only_token != deployer_token {
                break;
            }
            read_only_token = random_token()?;
        }
        if read_only_token == deployer_token {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "failed to generate distinct tokens",
            ));
        }
        published.push(exclusive_write_secret(deployer, &deployer_token, scope)?);
        published.push(exclusive_write_secret(read_only, &read_only_token, scope)?);
        published.push(exclusive_write_bytes(
            config_path,
            body.as_bytes(),
            0o600,
            scope,
        )?);
        let config_base = if cfg!(unix) {
            Path::new("/")
        } else {
            config_path.parent().unwrap_or(config_path)
        };
        let loaded = load_platform_config_from(config_path, config_base)?;
        if loaded.config.data.path != data_dir {
            return Err(PlatformError::new(
                ErrorCode::ConfigPathInvalid,
                "generated instance data path changed during validation",
            ));
        }
        Ok(loaded)
    })();
    if result.is_err() {
        remove_published_files(&published)?;
    }
    result
}

fn ensure_config_parent(path: &Path, scope: ServiceScope) -> Result<(), PlatformError> {
    let path = crate::instance_registry::normalize_real_path(path)?;
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        if matches!(component, std::path::Component::RootDir) {
            continue;
        }
        match fs::metadata(&current) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "instance config parent contains a non-directory",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                create_dir_mapped(&current, scope)?;
            }
            Err(_) => {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "cannot inspect instance config parent",
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::{PermissionsExt, symlink};
    use tempfile::TempDir;

    #[test]
    fn creates_explicit_data_authority_and_never_scans_siblings() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("ocd");
        let config = root.join("instances/dev/compute.toml");
        let data = temp.path().join("external-data");
        let name: InstanceName = "dev".parse().unwrap();
        create_instance(&root, ServiceScope::User, &config, &data, Some(&name)).unwrap();
        let base = if cfg!(unix) {
            Path::new("/")
        } else {
            config.parent().unwrap()
        };
        let loaded = load_platform_config_from(&config, base).unwrap();
        assert_eq!(
            loaded.config.data.path,
            crate::config_load::canonicalize_path(&data).unwrap()
        );
        assert_eq!(loaded.config.instance.name.as_ref(), Some(&name));
        assert!(loaded.config.dashboard.enabled);
        assert!(data.join("control.sqlite").exists());
        assert!(!config.parent().unwrap().join("data").exists());
        #[cfg(unix)]
        {
            assert_eq!(
                fs::metadata(&config).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(data.join("keys/deployer.token"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600,
            );
        }
        #[cfg(windows)]
        {
            assert!(open_compute_host::is_private_permissions(&config).unwrap());
            assert!(
                open_compute_host::is_private_permissions(&data.join("keys/deployer.token"))
                    .unwrap()
            );
        }
        let registry = InstanceRegistry::with_roots(temp.path().join("system"), root);
        assert!(registry.list_scope(ServiceScope::User).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn creation_uses_the_verified_real_data_path() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("ocd");
        let config = root.join("instances/dev/compute.toml");
        let actual = temp.path().join("actual");
        let alias = temp.path().join("alias");
        fs::create_dir(&actual).unwrap();
        symlink(&actual, &alias).unwrap();
        create_instance(
            &root,
            ServiceScope::User,
            &config,
            &alias.join("data"),
            None,
        )
        .unwrap();
        let loaded = load_platform_config_from(&config, Path::new("/")).unwrap();
        assert_eq!(
            loaded.config.data.path,
            actual.canonicalize().unwrap().join("data")
        );
        assert!(loaded.config.data.path.join("control.sqlite").exists());
    }

    #[test]
    fn rejects_existing_config_and_unknown_data_without_overwriting() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("ocd");
        let config = root.join("instances/dev/compute.toml");
        let data = root.join("instances/dev/data");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("unknown"), b"keep").unwrap();
        assert_eq!(
            create_instance(&root, ServiceScope::User, &config, &data, None)
                .unwrap_err()
                .code(),
            ErrorCode::PathInvalid,
        );
        assert_eq!(fs::read(data.join("unknown")).unwrap(), b"keep");
        assert!(!config.exists());
        fs::remove_file(data.join("unknown")).unwrap();
        fs::write(&config, b"existing").unwrap();
        assert_eq!(
            create_instance(&root, ServiceScope::User, &config, &data, None)
                .unwrap_err()
                .code(),
            ErrorCode::PathInvalid,
        );
        assert_eq!(fs::read(config).unwrap(), b"existing");
    }

    #[test]
    fn publish_failure_removes_only_files_created_by_this_attempt() {
        let temp = TempDir::new().unwrap();
        let deployer = temp.path().join("deployer.token");
        let read_only = temp.path().join("read-only.token");
        let config = temp.path().join("compute.toml");
        fs::write(&read_only, b"preexisting").unwrap();
        let error = publish_instance_files(
            &config,
            temp.path(),
            &deployer,
            &read_only,
            "unused",
            ServiceScope::User,
        )
        .unwrap_err();
        assert_eq!(error.code(), ErrorCode::PathInvalid);
        assert!(!deployer.exists() && !config.exists());
        assert_eq!(fs::read(read_only).unwrap(), b"preexisting");
    }
}
