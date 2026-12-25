//! Admin Bearer authentication using constant-time comparison.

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

/// Resolve `server.admin_auth` for an explicit operator service scope.
pub(crate) fn resolve_admin_auth_for_scope(
    reference: &SecretReference,
    scope: ServiceScope,
) -> Result<SecretString, PlatformError> {
    resolve_bearer_auth_for_scope(reference, scope)
}

/// Resolve one Bearer token using the same bounded env/file authority.
pub(crate) fn resolve_bearer_auth(
    reference: &SecretReference,
) -> Result<SecretString, PlatformError> {
    resolve_bearer_auth_inner(reference, None)
}

/// Resolve one Bearer token for an explicit operator service scope.
pub(crate) fn resolve_bearer_auth_for_scope(
    reference: &SecretReference,
    scope: ServiceScope,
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
    resolve_bearer_auth_inner(reference, service_account.as_deref())
}

fn resolve_bearer_auth_inner(
    reference: &SecretReference,
    service_account: Option<&str>,
) -> Result<SecretString, PlatformError> {
    let from_env = match &reference.env {
        Some(name) => match std::env::var(name) {
            Ok(value) if !value.is_empty() && value.len() <= MAX_SECRET_BYTES => Some(value),
            Ok(value) if value.len() > MAX_SECRET_BYTES => {
                return Err(PlatformError::new(
                    ErrorCode::SecretRefInvalid,
                    "Bearer auth secret exceeds the bounded size",
                ));
            }
            Ok(_) => {
                return Err(PlatformError::new(
                    ErrorCode::SecretRefInvalid,
                    "Bearer auth environment value is empty",
                ));
            }
            Err(_) if reference.file.is_none() => {
                return Err(PlatformError::new(
                    ErrorCode::SecretRefInvalid,
                    "Bearer auth environment variable is missing",
                ));
            }
            Err(_) => None,
        },
        None => None,
    };
    let from_file = match &reference.file {
        Some(path) => Some(read_secret_file(path, service_account)?),
        None => None,
    };
    match (from_env, from_file) {
        (Some(a), Some(b)) if a == b => Ok(SecretString::new(a)),
        (Some(_), Some(_)) => Err(PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "Bearer auth env and file values do not match",
        )),
        (Some(a), None) | (None, Some(a)) => Ok(SecretString::new(a)),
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
}
