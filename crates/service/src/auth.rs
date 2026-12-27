//! Admin Bearer authentication using constant-time comparison.

use crate::config_load::InstanceEnv;
use crate::instance_registry::ServiceScope;
use open_compute_core::config::SecretReference;
use open_compute_core::{ErrorCode, PlatformError, SecretString};
#[cfg(unix)]
use rustix::fs::{Mode, OFlags};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use subtle::ConstantTimeEq;

const MAX_SECRET_BYTES: usize = 256;

/// Resolve `server.admin_auth` from env and/or a 0600 no-follow file.
pub fn resolve_admin_auth(reference: &SecretReference) -> Result<SecretString, PlatformError> {
    resolve_bearer_auth(reference)
}

/// Resolve `server.admin_auth` preferring an explicit [`InstanceEnv`] over process env.
pub fn resolve_admin_auth_with_env(
    reference: &SecretReference,
    env: &InstanceEnv,
) -> Result<SecretString, PlatformError> {
    resolve_bearer_auth_with_env(reference, env)
}

/// Resolve `server.admin_auth` for an explicit operator service scope and [`InstanceEnv`].
pub(crate) fn resolve_admin_auth_for_scope_with_env(
    reference: &SecretReference,
    scope: ServiceScope,
    env: &InstanceEnv,
) -> Result<SecretString, PlatformError> {
    resolve_bearer_auth_for_scope_with_env(reference, scope, env)
}

/// Resolve one Bearer token using the same bounded env/file authority.
pub(crate) fn resolve_bearer_auth(
    reference: &SecretReference,
) -> Result<SecretString, PlatformError> {
    resolve_bearer_auth_inner(reference, None, None)
}

/// Resolve one Bearer token preferring an explicit [`InstanceEnv`] over process env.
pub(crate) fn resolve_bearer_auth_with_env(
    reference: &SecretReference,
    env: &InstanceEnv,
) -> Result<SecretString, PlatformError> {
    resolve_bearer_auth_inner(reference, None, Some(env))
}

/// Resolve one Bearer token for an explicit operator service scope and [`InstanceEnv`].
pub(crate) fn resolve_bearer_auth_for_scope_with_env(
    reference: &SecretReference,
    scope: ServiceScope,
    env: &InstanceEnv,
) -> Result<SecretString, PlatformError> {
    resolve_bearer_auth_for_scope_inner(reference, scope, Some(env))
}

fn resolve_bearer_auth_for_scope_inner(
    reference: &SecretReference,
    scope: ServiceScope,
    env: Option<&InstanceEnv>,
) -> Result<SecretString, PlatformError> {
    #[cfg(windows)]
    let service_account = if scope == ServiceScope::System {
        crate::service_manager::system_service_user()
            .ok()
            .map(|user| user.name)
    } else {
        None
    };
    #[cfg(not(windows))]
    let service_account: Option<String> = {
        let _ = scope;
        None
    };
    resolve_bearer_auth_inner(reference, service_account.as_deref(), env)
}

fn resolve_bearer_auth_inner(
    reference: &SecretReference,
    service_account: Option<&str>,
    env: Option<&InstanceEnv>,
) -> Result<SecretString, PlatformError> {
    let from_env = match &reference.env {
        Some(name) => {
            let value = match env {
                Some(instance_env) => instance_env.get_or_process(name),
                None => std::env::var(name).ok().map(SecretString::new),
            };
            match value {
                Some(secret)
                    if !secret.expose().is_empty() && secret.expose().len() <= MAX_SECRET_BYTES =>
                {
                    Some(secret)
                }
                Some(secret) if secret.expose().len() > MAX_SECRET_BYTES => {
                    return Err(PlatformError::new(
                        ErrorCode::SecretRefInvalid,
                        "Bearer auth secret exceeds the bounded size",
                    ));
                }
                Some(_) => {
                    return Err(PlatformError::new(
                        ErrorCode::SecretRefInvalid,
                        "Bearer auth environment value is empty",
                    ));
                }
                None if reference.file.is_none() => {
                    return Err(PlatformError::new(
                        ErrorCode::SecretRefInvalid,
                        "Bearer auth environment variable is missing",
                    ));
                }
                None => None,
            }
        }
        None => None,
    };
    let from_file = match &reference.file {
        Some(path) => Some(SecretString::new(read_secret_file(path, service_account)?)),
        None => None,
    };
    match (from_env, from_file) {
        (Some(a), Some(b)) if a.expose() == b.expose() => Ok(a),
        (Some(_), Some(_)) => Err(PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "Bearer auth env and file values do not match",
        )),
        (Some(a), None) | (None, Some(a)) => Ok(a),
        (None, None) => Err(PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "Bearer auth reference is missing",
        )),
    }
}

fn read_secret_file(path: &Path, service_account: Option<&str>) -> Result<String, PlatformError> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "configured Bearer auth path must be absolute",
        ));
    }
    let file = open_secret_file(path)?;
    let meta = file.metadata().map_err(|_| {
        PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "Bearer auth file could not be inspected",
        )
    })?;
    if !meta.file_type().is_file() {
        return Err(PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "Bearer auth file must be a regular file",
        ));
    }
    validate_secret_file_permissions(path, &meta, service_account)?;
    if meta.len() == 0 || meta.len() as usize > MAX_SECRET_BYTES {
        return Err(PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "Bearer auth secret exceeds the bounded size",
        ));
    }
    let mut buf = String::new();
    let mut file = file;
    file.read_to_string(&mut buf).map_err(|_| {
        PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "Bearer auth file is not valid UTF-8",
        )
    })?;
    let trimmed = buf.trim_end_matches(['\n', '\r']);
    if trimmed.is_empty() {
        return Err(PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "Bearer auth file is empty",
        ));
    }
    Ok(trimmed.to_string())
}

#[cfg(unix)]
fn open_secret_file(path: &Path) -> Result<File, PlatformError> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| {
        PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "Bearer auth file could not be opened without following links",
        )
    })?;
    Ok(File::from(fd))
}

#[cfg(windows)]
fn open_secret_file(path: &Path) -> Result<File, PlatformError> {
    open_compute_host::open_regular_nofollow(path, false, false, false).map_err(|_| {
        PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "Bearer auth file could not be opened without following links",
        )
    })
}

#[cfg(unix)]
fn validate_secret_file_permissions(
    _path: &Path,
    meta: &std::fs::Metadata,
    _service_account: Option<&str>,
) -> Result<(), PlatformError> {
    if meta.permissions().mode() & 0o777 != 0o600 {
        return Err(PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "Bearer auth file must have mode 0600",
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn validate_secret_file_permissions(
    path: &Path,
    _meta: &std::fs::Metadata,
    service_account: Option<&str>,
) -> Result<(), PlatformError> {
    let is_private = match service_account {
        Some(account) => open_compute_host::is_private_service_permissions(path, account),
        None => open_compute_host::is_private_permissions(path),
    }
    .map_err(|_| {
        PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "Bearer auth file permissions could not be inspected",
        )
    })?;
    if !is_private {
        return Err(PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "Bearer auth file must have private owner permissions",
        ));
    }
    Ok(())
}

/// Extract the Bearer credential value from an `Authorization` header.
#[must_use]
pub fn bearer_token(header: Option<&str>) -> Option<&str> {
    header?
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

/// Constant-time comparison of `Authorization` against `Bearer <secret>`.
#[must_use]
pub fn bearer_matches(header: Option<&str>, secret: &SecretString) -> bool {
    let presented = header.unwrap_or("");
    let expected = format!("Bearer {}", secret.expose());
    let left = Sha256::digest(presented.as_bytes());
    let right = Sha256::digest(expected.as_bytes());
    bool::from(left.as_slice().ct_eq(right.as_slice()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_secret_file_permissions_none_stays_strict() {
        let dir = tempfile::TempDir::new().unwrap();
        let private_path = dir.path().join("private-token");
        let exposed_path = dir.path().join("exposed-token");
        std::fs::write(&private_path, b"secret-token\n").unwrap();
        std::fs::write(&exposed_path, b"secret-token\n").unwrap();

        #[cfg(unix)]
        {
            std::fs::set_permissions(&private_path, std::fs::Permissions::from_mode(0o600))
                .unwrap();
            std::fs::set_permissions(&exposed_path, std::fs::Permissions::from_mode(0o644))
                .unwrap();
        }
        #[cfg(windows)]
        {
            open_compute_host::set_private_file_permissions(&private_path).unwrap();
            let status = std::process::Command::new("icacls")
                .arg(&exposed_path)
                .args(["/grant", "*S-1-5-32-545:(R)"])
                .status()
                .unwrap();
            assert!(status.success(), "icacls /grant failed");
            assert!(!open_compute_host::is_private_permissions(&exposed_path).unwrap());
        }

        let private_meta = std::fs::metadata(&private_path).unwrap();
        validate_secret_file_permissions(&private_path, &private_meta, None).unwrap();

        let exposed_meta = std::fs::metadata(&exposed_path).unwrap();
        assert_eq!(
            validate_secret_file_permissions(&exposed_path, &exposed_meta, None)
                .unwrap_err()
                .code(),
            ErrorCode::SecretRefInvalid
        );
    }

    #[test]
    fn resolve_bearer_auth_with_env_uses_explicit_instance_env_and_validates_file_match() {
        let dir = tempfile::TempDir::new().unwrap();
        let env_path = dir.path().join("instance.env");
        let token_file = dir.path().join("token.secret");
        std::fs::write(
            &env_path,
            b"TEST_TOKEN=from-instance-env-secret\nEMPTY_TOKEN=\n",
        )
        .unwrap();
        std::fs::write(&token_file, b"from-instance-env-secret\n").unwrap();
        #[cfg(unix)]
        {
            std::fs::set_permissions(&env_path, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        #[cfg(windows)]
        {
            open_compute_host::set_private_file_permissions(&env_path).unwrap();
            open_compute_host::set_private_file_permissions(&token_file).unwrap();
        }
        let env = crate::config_load::load_instance_env_file(&env_path, dir.path()).unwrap();

        let matched = SecretReference {
            env: Some("TEST_TOKEN".to_owned()),
            file: Some(token_file.clone()),
        };
        assert_eq!(
            resolve_bearer_auth_with_env(&matched, &env)
                .unwrap()
                .expose(),
            "from-instance-env-secret"
        );

        let empty_ref = SecretReference {
            env: Some("EMPTY_TOKEN".to_owned()),
            file: None,
        };
        assert_eq!(
            resolve_bearer_auth_with_env(&empty_ref, &env)
                .unwrap_err()
                .code(),
            ErrorCode::SecretRefInvalid
        );

        std::fs::write(&token_file, b"different-secret\n").unwrap();
        assert_eq!(
            resolve_bearer_auth_with_env(&matched, &env)
                .unwrap_err()
                .code(),
            ErrorCode::SecretRefInvalid
        );
    }
}
