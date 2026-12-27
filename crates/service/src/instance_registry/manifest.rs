//! Secure bounded OCD manifest reads, revisions, and atomic writes.

use super::{
    MANIFEST_NAME, MAX_MANIFEST_BYTES, OcdManifest, ServiceScope, ensure_ocd_root, manifest_invalid,
};
use open_compute_core::PlatformError;
#[cfg(unix)]
use open_compute_storage::fs::atomic_write;
#[cfg(windows)]
use std::fs::File;
#[cfg(unix)]
use std::fs::{self, File, OpenOptions};
use std::io::Read;
#[cfg(windows)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt as _, PermissionsExt};
use std::path::Path;

pub(super) fn read_manifest(root: &Path) -> Result<OcdManifest, PlatformError> {
    let Some(bytes) = read_manifest_bytes(root)? else {
        return Ok(OcdManifest::default());
    };
    let mut manifest: OcdManifest =
        toml::from_slice(&bytes).map_err(|_| manifest_invalid("ocd.toml is invalid"))?;
    manifest.server.resolve_paths(root)?;
    manifest.server.validate()?;
    if let Some(gateway) = &mut manifest.gateway {
        gateway.resolve_paths(root)?;
        gateway.validate()?;
        crate::config_load::validate_caddy_sources(gateway)?;
    }
    if let Some(external) = &manifest.external_ingress {
        let mut others = vec![manifest.server.public_addr()?];
        others.extend(manifest.server.admin_addr()?);
        if let Some(gateway) = &manifest.gateway {
            others.push(gateway.https_listen);
        }
        external.validate(&others)?;
    }
    manifest.artifacts.validate()?;
    manifest.metrics.validate()?;
    manifest.logging.validate()?;
    Ok(manifest)
}

fn read_manifest_bytes(root: &Path) -> Result<Option<Vec<u8>>, PlatformError> {
    let path = root.join(MANIFEST_NAME);
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(manifest_invalid("failed to open ocd.toml")),
    };
    let mut bytes = Vec::new();
    file.take(MAX_MANIFEST_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| manifest_invalid("failed to read ocd.toml"))?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(manifest_invalid("ocd.toml exceeds its size limit"));
    }
    Ok(Some(bytes))
}

pub(super) fn write_manifest(
    root: &Path,
    scope: ServiceScope,
    manifest: &OcdManifest,
    allow_unmapped_service_account: bool,
) -> Result<(), PlatformError> {
    ensure_ocd_root(root, scope, allow_unmapped_service_account)?;
    let body = toml::to_string_pretty(manifest)
        .map_err(|_| manifest_invalid("failed to encode ocd.toml"))?;
    let path = root.join(MANIFEST_NAME);
    if body.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(manifest_invalid("ocd.toml exceeds its size limit"));
    }
    #[cfg(unix)]
    {
        let _ = (scope, allow_unmapped_service_account);
        let prior_owner = fs::symlink_metadata(&path)
            .ok()
            .map(|meta| (meta.uid(), meta.gid()));
        atomic_write(&path, body.as_bytes())
            .map_err(|_| manifest_invalid("failed to persist ocd.toml"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .map_err(|_| manifest_invalid("failed to secure ocd.toml"))?;
        if rustix::process::geteuid().is_root()
            && let Some((uid, gid)) = prior_owner
        {
            rustix::fs::chown(
                &path,
                Some(rustix::fs::Uid::from_raw(uid)),
                Some(rustix::fs::Gid::from_raw(gid)),
            )
            .map_err(|_| manifest_invalid("failed to restore ocd.toml ownership"))?;
        }
        OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|file| file.sync_all())
            .map_err(|_| manifest_invalid("failed to sync ocd.toml"))
    }
    #[cfg(windows)]
    {
        let temp_path = root.join(format!(".tmp-{}", uuid::Uuid::now_v7().as_hyphenated()));
        let result = (|| -> Result<(), PlatformError> {
            let mut file = open_compute_host::open_regular_nofollow(&temp_path, true, true, true)
                .map_err(|_| manifest_invalid("failed to stage ocd.toml"))?;
            file.write_all(body.as_bytes())
                .map_err(|_| manifest_invalid("failed to write staged ocd.toml"))?;
            file.sync_all()
                .map_err(|_| manifest_invalid("failed to sync staged ocd.toml"))?;
            drop(file);
            match scope {
                ServiceScope::System => {
                    if !super::apply_system_service_acl(
                        &temp_path,
                        false,
                        allow_unmapped_service_account,
                        "failed to secure ocd.toml",
                    )? {
                        open_compute_host::set_private_file_permissions(&temp_path)
                            .map_err(|_| manifest_invalid("failed to secure ocd.toml"))?;
                    }
                }
                ServiceScope::User => {
                    open_compute_host::set_private_file_permissions(&temp_path)
                        .map_err(|_| manifest_invalid("failed to secure ocd.toml"))?;
                }
            }
            open_compute_host::atomic_replace_file(&temp_path, &path)
                .map_err(|_| manifest_invalid("failed to persist ocd.toml"))?;
            open_compute_host::sync_dir(root)
                .map_err(|_| manifest_invalid("failed to sync ocd.toml"))
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp_path);
        }
        result
    }
}
