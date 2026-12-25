//! Explicit, fail-closed removal of registered local instance state.

use crate::config_load::load_platform_config_from;
use crate::instance_ops::{
    read_daemon_registrations, resolve_exact_config_path, stale_unregister_command,
    write_missing_data_diagnosis,
};
use crate::instance_registry::{
    InstanceRecord, InstanceRegistry, RegisteredEntryInspection, RegisteredObjectAuthority,
    ServiceScope, validate_unique_records,
};
use crate::service_manager::ServiceManager;
use open_compute_core::{ErrorCode, InstanceSelector, PlatformError};
use open_compute_storage::lock::InspectLock;
use std::fs;
use std::io::{BufRead, IsTerminal, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug)]
struct PurgePlan {
    record: InstanceRecord,
    config_path: PathBuf,
    data_dir: PathBuf,
    external_authority: Option<String>,
}

/// Select and purge exactly one registered instance.
pub(crate) fn run_selected_purge(
    config: Option<&Path>,
    instance: Option<&InstanceSelector>,
    startup_cwd: &Path,
    registry: &InstanceRegistry,
    manager: &dyn ServiceManager,
    scope: ServiceScope,
    yes: bool,
    dry_run: bool,
    out: &mut impl Write,
) -> Result<(), PlatformError> {
    let record = select_record(config, instance, startup_cwd, registry, scope, out)?;
    purge_records(&[record], registry, manager, yes, dry_run, out)
}

/// Stop and unregister owned instances while retaining their local state.
pub(crate) fn unregister_preserving_data(
    records: &[InstanceRecord],
    registry: &InstanceRegistry,
    manager: &dyn ServiceManager,
    dry_run: bool,
    out: &mut impl Write,
) -> Result<(), PlatformError> {
    let plans = build_plans(records, registry, false)?;
    for plan in &plans {
        write_plan(plan, "UNINSTALL_RETAIN", out)?;
    }
    if dry_run {
        return Ok(());
    }
    if plans.is_empty() {
        return Ok(());
    }
    let _guards = offline_guards(&plans, registry, manager)?;
    for plan in &plans {
        registry.remove_record(&plan.record)?;
        writeln!(out, "INSTANCE_UNREGISTERED {}", plan.record.instance_id)
            .map_err(|_| io_failed())?;
    }
    Ok(())
}

/// Purge all supplied records after validating the complete deletion set.
pub(crate) fn purge_records(
    records: &[InstanceRecord],
    registry: &InstanceRegistry,
    manager: &dyn ServiceManager,
    yes: bool,
    dry_run: bool,
    out: &mut impl Write,
) -> Result<(), PlatformError> {
    let plans = build_plans(records, registry, true)?;
    for plan in &plans {
        write_plan(plan, "PURGE_PLAN", out)?;
    }
    if dry_run {
        writeln!(out, "PURGE_DRY_RUN_OK instances={}", plans.len()).map_err(|_| io_failed())?;
        return Ok(());
    }
    let stdin = std::io::stdin();
    let stderr = std::io::stderr();
    confirm(
        &plans,
        yes,
        stdin.is_terminal(),
        &mut stdin.lock(),
        &mut stderr.lock(),
    )?;
    if plans.is_empty() {
        writeln!(out, "PURGE_OK instances=0").map_err(|_| io_failed())?;
        return Ok(());
    }
    let _guards = offline_guards(&plans, registry, manager)?;
    for plan in &plans {
        if let Err(error) = delete_state_roots(plan, out) {
            write_remaining(&plans, out)?;
            return Err(error);
        }
    }
    for plan in &plans {
        if let Err(error) = registry.remove_record(&plan.record) {
            write_remaining(&plans, out)?;
            return Err(error);
        }
        writeln!(out, "INSTANCE_UNREGISTERED {}", plan.record.instance_id)
            .map_err(|_| io_failed())?;
        if let Err(error) = delete_config(plan, out) {
            write_remaining(&plans, out)?;
            return Err(error);
        }
    }
    writeln!(out, "PURGE_OK instances={}", plans.len()).map_err(|_| io_failed())?;
    Ok(())
}

struct InspectedScope {
    healthy: Vec<InstanceRecord>,
    missing: Vec<(PathBuf, Option<String>, PathBuf)>,
    invalid: Vec<(PathBuf, PlatformError)>,
}

fn inspect_scope(
    registry: &InstanceRegistry,
    scope: ServiceScope,
) -> Result<InspectedScope, PlatformError> {
    let mut healthy = Vec::new();
    let mut missing = Vec::new();
    let mut invalid = Vec::new();
    for entry in registry.inspect_scope_entries(scope)? {
        match entry {
            RegisteredEntryInspection::Healthy(record) => healthy.push(record),
            RegisteredEntryInspection::MissingData {
                config_path,
                name,
                data_path,
            } => missing.push((config_path, name, data_path)),
            RegisteredEntryInspection::Invalid { config_path, error } => {
                invalid.push((config_path, error));
            }
        }
    }
    Ok(InspectedScope {
        healthy,
        missing,
        invalid,
    })
}

fn select_record(
    config: Option<&Path>,
    instance: Option<&InstanceSelector>,
    startup_cwd: &Path,
    registry: &InstanceRegistry,
    scope: ServiceScope,
    out: &mut impl Write,
) -> Result<InstanceRecord, PlatformError> {
    match (config, instance) {
        (None, None) => Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "purge requires exactly one `--instance <id>` or `--config <exact-path>` selector",
        )),
        (Some(_), Some(_)) => Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "--instance and --config are mutually exclusive",
        )),
        (None, Some(selector)) => {
            let inspected = inspect_scope(registry, scope)?;
            validate_unique_records(&inspected.healthy)?;
            let healthy_match = inspected.healthy.into_iter().find(|record| {
                record.instance_id == selector.as_str()
                    || record.name.as_deref() == Some(selector.as_str())
            });
            let daemon_regs = read_daemon_registrations(registry.root_for(scope))
                .ok()
                .flatten();
            let matched_missing = inspected
                .missing
                .iter()
                .filter(|(config_path, name, _)| {
                    name.as_deref() == Some(selector.as_str())
                        || daemon_regs.as_ref().is_some_and(|regs| {
                            regs.iter().any(|reg| {
                                reg.instance_id == selector.as_str()
                                    && &reg.config_path == config_path
                            })
                        })
                })
                .collect::<Vec<_>>();
            if let Some(record) = healthy_match {
                if !matched_missing.is_empty() {
                    return Err(PlatformError::new(
                        ErrorCode::InstanceRegistryInvalid,
                        "selector ambiguously matches both healthy and missing-data registrations",
                    ));
                }
                return Ok(record);
            }
            if matched_missing.len() == 1 {
                let (config_path, _, data_path) = matched_missing[0];
                return Err(write_missing_data_diagnosis(
                    scope,
                    config_path,
                    data_path,
                    out,
                ));
            }
            if matched_missing.len() > 1 {
                return Err(PlatformError::new(
                    ErrorCode::InstanceRegistryInvalid,
                    "multiple missing-data registrations match the requested selector",
                ));
            }
            if !inspected.missing.is_empty() {
                for (config_path, _, data_path) in &inspected.missing {
                    if config_path.to_string_lossy().chars().any(char::is_control)
                        || data_path.to_string_lossy().chars().any(char::is_control)
                    {
                        return Err(PlatformError::new(
                            ErrorCode::PathInvalid,
                            "registered instance path contains control characters",
                        ));
                    }
                }
                for (config_path, _, data_path) in &inspected.missing {
                    let command = stale_unregister_command(scope, config_path);
                    writeln!(
                        out,
                        "INSTANCE_DATA_MISSING config={} data={} unregister=`{command}`",
                        config_path.display(),
                        data_path.display(),
                    )
                    .map_err(|_| io_failed())?;
                }
                return Err(PlatformError::new(
                    ErrorCode::InstanceRegistryInvalid,
                    "registered instance data is missing and the selector cannot be verified safely; inspect the reported entries",
                ));
            }
            if !inspected.invalid.is_empty() {
                return Err(PlatformError::new(
                    ErrorCode::InstanceRegistryInvalid,
                    "registered instance manifest contains an invalid entry",
                ));
            }
            Err(PlatformError::new(
                ErrorCode::InstanceNotFound,
                "instance is not registered",
            ))
        }
        (Some(config), None) => {
            let exact = resolve_exact_config_path(startup_cwd, config)?;
            let inspected = inspect_scope(registry, scope)?;
            if let Some((config_path, _, data_path)) = inspected
                .missing
                .iter()
                .find(|(config_path, _, _)| config_path == &exact)
            {
                return Err(write_missing_data_diagnosis(
                    scope,
                    config_path,
                    data_path,
                    out,
                ));
            }
            if let Some((_, error)) = inspected
                .invalid
                .into_iter()
                .find(|(config_path, _)| config_path == &exact)
            {
                return Err(error);
            }
            validate_unique_records(&inspected.healthy)?;
            if let Some(record) = inspected
                .healthy
                .iter()
                .find(|record| record.config_path() == exact)
            {
                return Ok(record.clone());
            }
            if let Ok(loaded) = load_platform_config_from(&exact, startup_cwd)
                && let Some(record) = inspected
                    .healthy
                    .into_iter()
                    .find(|record| record.config_path() == loaded.path)
            {
                return Ok(record);
            }
            Err(PlatformError::new(
                ErrorCode::InstanceNotFound,
                "the exact purge configuration is not registered",
            ))
        }
    }
}

fn build_plans(
    records: &[InstanceRecord],
    registry: &InstanceRegistry,
    destructive: bool,
) -> Result<Vec<PurgePlan>, PlatformError> {
    let scope = records.first().map(|record| record.service_scope);
    if records
        .iter()
        .any(|record| Some(record.service_scope) != scope)
    {
        return Err(PlatformError::new(
            ErrorCode::InstanceRegistryInvalid,
            "purge cannot span OCD scopes",
        ));
    }
    let inspected = match scope {
        Some(scope) => inspect_scope(registry, scope)?,
        None => InspectedScope {
            healthy: Vec::new(),
            missing: Vec::new(),
            invalid: Vec::new(),
        },
    };
    validate_unique_records(&inspected.healthy)?;
    let mut plans = Vec::with_capacity(records.len());
    for record in records {
        record.instance_id()?;
        if !inspected.healthy.contains(record) {
            return Err(PlatformError::new(
                ErrorCode::InstanceRegistryInvalid,
                "selected instance no longer matches the OCD manifest",
            ));
        }
        let config_path = record.config_path().to_owned();
        let data_dir = PathBuf::from(&record.data_path);
        let external_authority = match &record.object_authority {
            RegisteredObjectAuthority::Local => None,
            RegisteredObjectAuthority::S3 {
                endpoint, bucket, ..
            } => Some(format!("s3 endpoint={endpoint} bucket={bucket}")),
        };
        let plan = PurgePlan {
            record: record.clone(),
            config_path,
            data_dir,
            external_authority,
        };
        validate_printable_plan(&plan)?;
        if destructive {
            validate_plan_paths(&plan)?;
        }
        plans.push(plan);
    }
    if destructive {
        if !inspected.invalid.is_empty() {
            return Err(PlatformError::new(
                ErrorCode::InstanceRegistryInvalid,
                "cannot safely verify non-selected instance paths because ocd.toml contains an invalid entry",
            ));
        }
        let missing_protected = inspected
            .missing
            .into_iter()
            .map(|(config_path, _, data_path)| (config_path, data_path))
            .collect::<Vec<_>>();
        validate_no_overlaps(&plans, &inspected.healthy, &missing_protected)?;
        for plan in &plans {
            validate_delete_tree(&plan.data_dir)?;
        }
    }
    Ok(plans)
}

fn validate_printable_plan(plan: &PurgePlan) -> Result<(), PlatformError> {
    let unsafe_path = [&plan.config_path, &plan.data_dir]
        .into_iter()
        .any(|path| path.to_string_lossy().chars().any(char::is_control));
    let unsafe_authority = plan
        .external_authority
        .as_deref()
        .is_some_and(|value| value.chars().any(char::is_control));
    if unsafe_path || unsafe_authority {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "lifecycle plan contains control characters",
        ));
    }
    Ok(())
}

fn validate_plan_paths(plan: &PurgePlan) -> Result<(), PlatformError> {
    #[cfg(unix)]
    let home = std::env::var_os("HOME").map(PathBuf::from);
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
    for path in [&plan.config_path, &plan.data_dir] {
        if !path.is_absolute()
            || path.parent().is_none()
            || home.as_deref() == Some(path.as_path())
            || path
                .components()
                .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
        {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "purge target is not a safe exact absolute path",
            ));
        }
        if let Ok(meta) = fs::symlink_metadata(path)
            && open_compute_host::is_reparse_point(&meta)
        {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "purge refuses a symlink target",
            ));
        }
        validate_no_symlink_ancestors(path)?;
    }
    if let Ok(meta) = fs::symlink_metadata(&plan.config_path)
        && (!meta.is_file() || link_count(&plan.config_path, &meta)? != 1)
    {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "purge config must be a uniquely owned regular file",
        ));
    }
    if path_starts_with(&plan.config_path, &plan.data_dir) {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "purge config and data roots must not overlap",
        ));
    }
    Ok(())
}

fn validate_no_overlaps(
    plans: &[PurgePlan],
    all_records: &[InstanceRecord],
    missing_protected: &[(PathBuf, PathBuf)],
) -> Result<(), PlatformError> {
    let selected: std::collections::HashSet<&str> = plans
        .iter()
        .map(|plan| plan.record.instance_id.as_str())
        .collect();
    let mut protected = Vec::new();
    for record in all_records {
        if selected.contains(record.instance_id.as_str()) {
            continue;
        }
        protected.push(PathBuf::from(&record.data_path));
        protected.push(record.config_path().to_owned());
    }
    for (config_path, data_path) in missing_protected {
        protected.push(data_path.clone());
        protected.push(config_path.clone());
    }
    let deletion_roots = plans.iter().map(|plan| &plan.data_dir).collect::<Vec<_>>();
    for (index, root) in deletion_roots.iter().enumerate() {
        if deletion_roots
            .iter()
            .skip(index + 1)
            .any(|other| overlaps(root, other))
            || protected.iter().any(|other| overlaps(root, other))
        {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "purge refuses overlapping instance roots",
            ));
        }
    }
    Ok(())
}

fn overlaps(left: &Path, right: &Path) -> bool {
    path_starts_with(left, right) || path_starts_with(right, left)
}

fn path_starts_with(path: &Path, prefix: &Path) -> bool {
    #[cfg(unix)]
    {
        path.starts_with(prefix)
    }
    #[cfg(windows)]
    {
        let mut p_it = path.components();
        for pref in prefix.components() {
            let Some(part) = p_it.next() else {
                return false;
            };
            let left = part.as_os_str().to_string_lossy().to_ascii_lowercase();
            let right = pref.as_os_str().to_string_lossy().to_ascii_lowercase();
            if left != right {
                return false;
            }
        }
        true
    }
}

fn link_count(path: &Path, meta: &fs::Metadata) -> Result<u64, PlatformError> {
    #[cfg(unix)]
    {
        let _ = path;
        Ok(meta.nlink())
    }
    #[cfg(windows)]
    {
        let _ = meta;
        open_compute_host::path_link_count(path).map_err(|_| {
            PlatformError::new(
                ErrorCode::PathInvalid,
                "failed to inspect purge entry link count",
            )
        })
    }
}

fn validate_delete_tree(root: &Path) -> Result<(), PlatformError> {
    validate_no_symlink_ancestors(root)?;
    let meta = match fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "failed to inspect purge root",
            ));
        }
    };
    if !meta.is_dir() || open_compute_host::is_reparse_point(&meta) {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "purge root must be a real directory",
        ));
    }
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)
            .map_err(|_| PlatformError::new(ErrorCode::PathInvalid, "failed to read purge tree"))?
        {
            let entry = entry.map_err(|_| {
                PlatformError::new(ErrorCode::PathInvalid, "failed to read purge tree entry")
            })?;
            let meta = fs::symlink_metadata(entry.path()).map_err(|_| {
                PlatformError::new(ErrorCode::PathInvalid, "failed to inspect purge tree entry")
            })?;
            if open_compute_host::is_reparse_point(&meta) {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "purge tree contains a symlink",
                ));
            }
            if meta.is_dir() {
                pending.push(entry.path());
            } else if !meta.is_file() || link_count(&entry.path(), &meta)? != 1 {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "purge tree contains an ambiguous filesystem entry",
                ));
            }
        }
    }
    Ok(())
}

fn validate_no_symlink_ancestors(path: &Path) -> Result<(), PlatformError> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        if matches!(component, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        match fs::symlink_metadata(&current) {
            Ok(meta) if open_compute_host::is_reparse_point(&meta) => {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "purge target has a symlink ancestor",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(_) => {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "failed to inspect purge target ancestry",
                ));
            }
        }
    }
    Ok(())
}

fn write_plan(plan: &PurgePlan, prefix: &str, out: &mut impl Write) -> Result<(), PlatformError> {
    writeln!(
        out,
        "{prefix} instance={} config={} data_dir={}",
        plan.record.instance_id,
        plan.config_path.display(),
        plan.data_dir.display()
    )
    .map_err(|_| io_failed())?;
    if let Some(authority) = &plan.external_authority {
        writeln!(
            out,
            "{prefix}_EXTERNAL_RETAINED {authority}; delete external objects manually if intended"
        )
        .map_err(|_| io_failed())?;
    }
    Ok(())
}

fn confirm(
    plans: &[PurgePlan],
    yes: bool,
    terminal: bool,
    input: &mut impl BufRead,
    error: &mut impl Write,
) -> Result<(), PlatformError> {
    if yes || plans.is_empty() {
        return Ok(());
    }
    if !terminal {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "non-interactive purge requires `--yes`",
        ));
    }
    let confirmation = plans
        .iter()
        .map(|plan| {
            let mut item = format!(
                "instance={} config={} data={}",
                plan.record.instance_id,
                plan.config_path.display(),
                plan.data_dir.display()
            );
            if let Some(authority) = &plan.external_authority {
                item.push_str(&format!(" retained={authority}"));
            }
            item
        })
        .collect::<Vec<_>>()
        .join("; ");
    let confirmation = format!("purge {confirmation}");
    writeln!(
        error,
        "Type `{confirmation}` to irreversibly delete the listed local paths:"
    )
    .map_err(|_| io_failed())?;
    let mut line = String::new();
    input.read_line(&mut line).map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigInvalid,
            "failed to read purge confirmation",
        )
    })?;
    if line.trim() != confirmation {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "purge confirmation did not match the exact instance set",
        ));
    }
    Ok(())
}

fn offline_guards(
    plans: &[PurgePlan],
    registry: &InstanceRegistry,
    manager: &dyn ServiceManager,
) -> Result<(crate::run::DaemonLock, Vec<InspectLock>), PlatformError> {
    let first = plans.first().ok_or_else(|| {
        PlatformError::new(ErrorCode::InstanceNotFound, "no instance was selected")
    })?;
    let scope = first.record.service_scope;
    if plans.iter().any(|plan| plan.record.service_scope != scope)
        || manager.is_active(scope)?
        || crate::instance_ops::read_daemon(registry.root_for(scope))?.is_some()
    {
        return Err(PlatformError::new(
            ErrorCode::InstanceRegistryInvalid,
            "purge requires one offline OCD scope",
        ));
    }
    let scope_lock = crate::run::DaemonLock::acquire(registry.root_for(scope))?;
    let mut locks = Vec::with_capacity(plans.len());
    for plan in plans {
        let lock_path = plan.data_dir.join("platform.lock");
        let lock = InspectLock::try_acquire(&lock_path)?.ok_or_else(|| {
            PlatformError::new(
                ErrorCode::InstanceRegistryInvalid,
                "instance data is still locked",
            )
        })?;
        locks.push(lock);
    }
    Ok((scope_lock, locks))
}

fn delete_state_roots(plan: &PurgePlan, out: &mut impl Write) -> Result<(), PlatformError> {
    validate_delete_tree(&plan.data_dir)?;
    remove_tree(&plan.data_dir)?;
    writeln!(out, "PURGE_REMOVED {}", plan.data_dir.display()).map_err(|_| io_failed())?;
    Ok(())
}

fn delete_config(plan: &PurgePlan, out: &mut impl Write) -> Result<(), PlatformError> {
    validate_no_symlink_ancestors(&plan.config_path)?;
    match fs::remove_file(&plan.config_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "failed to remove purge config",
            ));
        }
    }
    writeln!(out, "PURGE_REMOVED {}", plan.config_path.display()).map_err(|_| io_failed())?;
    Ok(())
}

fn remove_tree(path: &Path) -> Result<(), PlatformError> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to remove purge tree; previously reported removals are complete and unreported paths remain",
        )),
    }
}

fn write_remaining(plans: &[PurgePlan], out: &mut impl Write) -> Result<(), PlatformError> {
    for plan in plans {
        for path in [&plan.config_path, &plan.data_dir] {
            if fs::symlink_metadata(path).is_ok() {
                writeln!(out, "PURGE_REMAINS {}", path.display()).map_err(|_| io_failed())?;
            }
        }
        if let Some(authority) = &plan.external_authority {
            writeln!(out, "PURGE_REMAINS {authority}").map_err(|_| io_failed())?;
        }
    }
    Ok(())
}

fn io_failed() -> PlatformError {
    PlatformError::new(ErrorCode::Internal, "failed to write lifecycle output")
}

#[cfg(all(test, unix))]
#[path = "instance_purge_tests.rs"]
mod tests;
