//! Bounded pinned-commit Git subtree checkout without invoking external `git`.

use super::{
    create_private_dir, import_http, invalid, not_found, unavailable, valid_oid, validate_branch,
    validate_directory, write_private_file,
};
use gix::objs::tree::EntryKind;
use open_compute_core::{ErrorCode, PlatformError};
use std::path::{Path, PathBuf};

/// Hard resource limits enforced during pinned-commit Git subtree extraction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CheckoutLimits {
    /// Maximum number of regular files extracted.
    pub max_files: usize,
    /// Maximum total extracted bytes across all regular files.
    pub max_total_bytes: u64,
    /// Maximum nested directory depth beneath the pinned subtree root.
    pub max_depth: usize,
}

impl Default for CheckoutLimits {
    fn default() -> Self {
        Self {
            max_files: 4_096,
            max_total_bytes: 64 * 1024 * 1024,
            max_depth: 32,
        }
    }
}

/// Summary of one verified pinned-commit subtree extraction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CheckedOutSubtree {
    /// Exact lowercase 40-hex commit OID that was extracted.
    pub commit_oid: String,
    /// Normalized repository subdirectory (`""` for repository root).
    pub subdir: String,
    /// Total regular files written into the target directory.
    pub files_written: usize,
    /// Total regular-file bytes written into the target directory.
    pub total_bytes: u64,
}

/// Validate a remote Git HTTPS URL and reject embedded credentials, non-HTTPS schemes,
/// queries/fragments, non-443 ports, and non-public IP literals.
pub fn validate_safe_remote_url(remote: &str) -> Result<String, PlatformError> {
    import_http::canonical_public_https_remote(remote)
}

/// Resolve `HEAD`, a branch/tag reference, or an exact 40-hex commit OID in `repo_dir`
/// into a canonical lowercase 40-hex commit OID.
pub fn resolve_commit_oid(repo_dir: &Path, git_ref: Option<&str>) -> Result<String, PlatformError> {
    validate_directory(repo_dir)?;
    let repository = gix::open(repo_dir).map_err(|_| unavailable())?;
    let object_id = match git_ref {
        None | Some("HEAD") => repository.head_id().map_err(|_| not_found())?.detach(),
        Some(value) if valid_oid(value) => {
            gix::ObjectId::from_hex(value.as_bytes()).map_err(|_| invalid())?
        }
        Some(value) => {
            let full_ref = resolve_reference_name(&repository, value)?;
            let mut reference = repository
                .find_reference(&full_ref)
                .map_err(|_| not_found())?;
            reference.peel_to_id().map_err(|_| not_found())?.detach()
        }
    };
    let commit = repository
        .find_object(object_id)
        .map_err(|_| not_found())?
        .peel_to_kind(gix::object::Kind::Commit)
        .map_err(|_| not_found())?;
    Ok(commit.id.to_string())
}

/// Extract ONLY regular files inside `subdir` at exact `commit_oid` from `repo_dir` into
/// `target_dir`, enforcing `limits` and explicitly rejecting path traversal (`..`), symlinks,
/// and `.gitmodules`/submodules.
pub fn checkout_pinned_subtree(
    repo_dir: &Path,
    commit_oid: &str,
    subdir: &str,
    target_dir: &Path,
    limits: CheckoutLimits,
) -> Result<CheckedOutSubtree, PlatformError> {
    if limits.max_files == 0 || limits.max_total_bytes == 0 || limits.max_depth == 0 {
        return Err(PlatformError::new(
            ErrorCode::LimitInvalid,
            "Git checkout limits must be strictly positive",
        ));
    }
    if !valid_oid(commit_oid) {
        return Err(invalid());
    }
    let subdir_parts = parse_subdir_components(subdir)?;
    let normalized_subdir = subdir_parts.join("/");

    validate_directory(repo_dir)?;
    let repository = gix::open(repo_dir).map_err(|_| unavailable())?;
    let object_id = gix::ObjectId::from_hex(commit_oid.as_bytes()).map_err(|_| invalid())?;
    let commit = repository
        .find_object(object_id)
        .map_err(|_| not_found())?
        .peel_to_kind(gix::object::Kind::Commit)
        .map_err(|_| not_found())?
        .into_commit();
    let root_tree = commit.tree().map_err(|_| unavailable())?;
    reject_root_gitmodules(&root_tree)?;

    let subtree_id = locate_subtree(&repository, root_tree.id, &subdir_parts)?;
    let created_target = prepare_empty_target_dir(target_dir)?;

    let mut state = ExtractionState {
        limits,
        files_written: 0,
        total_bytes: 0,
    };
    let result = extract_tree(&repository, subtree_id, target_dir, 0, &mut state);
    if let Err(error) = result {
        cleanup_failed_checkout(target_dir, created_target);
        return Err(error);
    }

    Ok(CheckedOutSubtree {
        commit_oid: commit_oid.to_owned(),
        subdir: normalized_subdir,
        files_written: state.files_written,
        total_bytes: state.total_bytes,
    })
}

struct ExtractionState {
    limits: CheckoutLimits,
    files_written: usize,
    total_bytes: u64,
}

fn resolve_reference_name(
    repository: &gix::Repository,
    value: &str,
) -> Result<String, PlatformError> {
    if value.starts_with("refs/heads/") || value.starts_with("refs/tags/") {
        let suffix = value
            .strip_prefix("refs/heads/")
            .or_else(|| value.strip_prefix("refs/tags/"))
            .ok_or_else(invalid)?;
        validate_branch(suffix)?;
        return Ok(value.to_owned());
    }
    validate_branch(value)?;
    let branch = format!("refs/heads/{value}");
    if repository
        .try_find_reference(&branch)
        .map_err(|_| unavailable())?
        .is_some()
    {
        Ok(branch)
    } else {
        Ok(format!("refs/tags/{value}"))
    }
}

fn parse_subdir_components(subdir: &str) -> Result<Vec<&str>, PlatformError> {
    if subdir.is_empty() || subdir == "." {
        return Ok(Vec::new());
    }
    if subdir.len() > 1024
        || subdir.starts_with('/')
        || subdir.ends_with('/')
        || subdir.contains('\\')
        || subdir.bytes().any(|b| b == 0)
    {
        return Err(path_invalid("Git checkout subdirectory path is invalid"));
    }
    let mut parts = Vec::new();
    for segment in subdir.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.eq_ignore_ascii_case(".git")
            || segment.eq_ignore_ascii_case(".gitmodules")
        {
            return Err(path_invalid(
                "Git checkout subdirectory contains a forbidden path component",
            ));
        }
        parts.push(segment);
    }
    Ok(parts)
}

fn reject_root_gitmodules(root_tree: &gix::Tree<'_>) -> Result<(), PlatformError> {
    for entry in root_tree.iter() {
        let entry = entry.map_err(|_| unavailable())?;
        let name = std::str::from_utf8(entry.filename().as_ref())
            .map_err(|_| path_invalid("Git tree contains a non-UTF-8 entry name"))?;
        if name.eq_ignore_ascii_case(".gitmodules") {
            return Err(submodule_rejected());
        }
    }
    Ok(())
}

fn locate_subtree(
    repository: &gix::Repository,
    mut current_tree_id: gix::ObjectId,
    components: &[&str],
) -> Result<gix::ObjectId, PlatformError> {
    for component in components {
        let tree = repository
            .find_tree(current_tree_id)
            .map_err(|_| not_found())?;
        let mut matched = None;
        for entry in tree.iter() {
            let entry = entry.map_err(|_| unavailable())?;
            let name = std::str::from_utf8(entry.filename().as_ref())
                .map_err(|_| path_invalid("Git tree contains a non-UTF-8 entry name"))?;
            if name == *component {
                matched = Some((entry.mode().kind(), entry.oid().to_owned()));
                break;
            }
        }
        let Some((kind, next_id)) = matched else {
            return Err(not_found());
        };
        match kind {
            EntryKind::Tree => current_tree_id = next_id,
            EntryKind::Link => {
                return Err(path_invalid(
                    "Git checkout rejected symlink on subdirectory path",
                ));
            }
            EntryKind::Commit => return Err(submodule_rejected()),
            EntryKind::Blob | EntryKind::BlobExecutable => {
                return Err(path_invalid(
                    "Git checkout subdirectory resolved to a file instead of a directory",
                ));
            }
        }
    }
    Ok(current_tree_id)
}

fn prepare_empty_target_dir(target_dir: &Path) -> Result<bool, PlatformError> {
    match std::fs::symlink_metadata(target_dir) {
        Ok(metadata) => {
            if !metadata.is_dir() || open_compute_host::is_reparse_point(&metadata) {
                return Err(path_invalid(
                    "Git checkout target must be a regular directory",
                ));
            }
            if std::fs::read_dir(target_dir)
                .map_err(|_| unavailable())?
                .next()
                .is_some()
            {
                return Err(path_invalid("Git checkout target directory must be empty"));
            }
            Ok(false)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            create_private_dir(target_dir)?;
            Ok(true)
        }
        Err(_) => Err(unavailable()),
    }
}

fn extract_tree(
    repository: &gix::Repository,
    tree_id: gix::ObjectId,
    dest_dir: &Path,
    depth: usize,
    state: &mut ExtractionState,
) -> Result<(), PlatformError> {
    if depth > state.limits.max_depth {
        return Err(limit_exceeded(
            "Git checkout exceeded maximum directory depth",
        ));
    }
    let tree = repository.find_tree(tree_id).map_err(|_| unavailable())?;
    for entry in tree.iter() {
        let entry = entry.map_err(|_| unavailable())?;
        let name = validate_tree_entry_name(entry.filename().as_ref())?;
        let dest_path: PathBuf = dest_dir.join(name);
        match entry.mode().kind() {
            EntryKind::Tree => {
                let next_depth = depth
                    .checked_add(1)
                    .filter(|value| *value <= state.limits.max_depth)
                    .ok_or_else(|| {
                        limit_exceeded("Git checkout exceeded maximum directory depth")
                    })?;
                create_private_dir(&dest_path)?;
                extract_tree(
                    repository,
                    entry.oid().to_owned(),
                    &dest_path,
                    next_depth,
                    state,
                )?;
            }
            EntryKind::Blob | EntryKind::BlobExecutable => {
                state.files_written = state
                    .files_written
                    .checked_add(1)
                    .filter(|count| *count <= state.limits.max_files)
                    .ok_or_else(|| limit_exceeded("Git checkout exceeded maximum file count"))?;
                let object = repository
                    .find_object(entry.oid().to_owned())
                    .map_err(|_| unavailable())?;
                if object.kind != gix::object::Kind::Blob {
                    return Err(unavailable());
                }
                let blob_len = u64::try_from(object.data.len())
                    .map_err(|_| limit_exceeded("Git checkout exceeded maximum total byte size"))?;
                state.total_bytes = state
                    .total_bytes
                    .checked_add(blob_len)
                    .filter(|total| *total <= state.limits.max_total_bytes)
                    .ok_or_else(|| {
                        limit_exceeded("Git checkout exceeded maximum total byte size")
                    })?;
                write_private_file(&dest_path, &object.data)?;
                if matches!(entry.mode().kind(), EntryKind::BlobExecutable) {
                    set_executable_private_permissions(&dest_path)?;
                }
            }
            EntryKind::Link => {
                return Err(path_invalid(
                    "Git checkout rejected symlink entry in repository tree",
                ));
            }
            EntryKind::Commit => {
                return Err(submodule_rejected());
            }
        }
    }
    Ok(())
}

fn validate_tree_entry_name(raw: &[u8]) -> Result<&str, PlatformError> {
    let name = std::str::from_utf8(raw)
        .map_err(|_| path_invalid("Git tree entry name is not valid UTF-8"))?;
    if name.eq_ignore_ascii_case(".gitmodules") {
        return Err(submodule_rejected());
    }
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.eq_ignore_ascii_case(".git")
        || name.contains('/')
        || name.contains('\\')
        || name.bytes().any(|b| b == 0)
    {
        return Err(path_invalid("Git tree entry name is unsafe"));
    }
    Ok(name)
}

fn set_executable_private_permissions(path: &Path) -> Result<(), PlatformError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|_| unavailable())?;
    }
    #[cfg(not(unix))]
    {
        super::set_private_permissions(path, false)?;
    }
    Ok(())
}

fn cleanup_failed_checkout(target_dir: &Path, created_target: bool) {
    if created_target {
        let _ = std::fs::remove_dir_all(target_dir);
    } else if let Ok(entries) = std::fs::read_dir(target_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                if meta.is_dir() && !open_compute_host::is_reparse_point(&meta) {
                    let _ = std::fs::remove_dir_all(path);
                } else {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
}

fn path_invalid(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::PathInvalid, message)
}

fn submodule_rejected() -> PlatformError {
    PlatformError::new(
        ErrorCode::ConfigInvalid,
        "Git checkout rejected repository containing .gitmodules or submodule entries",
    )
}

fn limit_exceeded(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::ResourceLimitExceeded, message)
}

#[cfg(test)]
#[path = "checkout_tests.rs"]
mod tests;
