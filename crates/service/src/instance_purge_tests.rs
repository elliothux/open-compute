use super::*;
use crate::instance_registry::ServiceScope;
use crate::service_manager::FakeServiceManager;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::time::SystemTime;
use tempfile::TempDir;

fn write_config(root: &Path, data: &Path, objects: &Path) -> PathBuf {
    fs::create_dir_all(root).unwrap();
    fs::create_dir_all(data).unwrap();
    fs::create_dir_all(objects).unwrap();
    fs::set_permissions(data, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(objects, fs::Permissions::from_mode(0o700)).unwrap();
    let admin = root.join("admin.token");
    let deployer = root.join("deployer.token");
    let read_only = root.join("read-only.token");
    for path in [&admin, &deployer, &read_only] {
        fs::write(path, b"secret-value\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let config = root.join("compute.toml");
    fs::write(
        &config,
        format!(
            r#"
[auth]
deployer_auth = {{ file = "{}" }}
read_only_auth = {{ file = "{}" }}

[data]
path = "{}"
master_key_file = "{}"

[storage]
backend = "local"
prefix = "system/"

[cache]
max_bytes = 1048576
high_watermark_ratio = 0.9
low_watermark_ratio = 0.8
max_artifact_bytes = 65536
"#,
            deployer.display(),
            read_only.display(),
            data.display(),
            data.join("keys/master.key").display(),
        ),
    )
    .unwrap();
    config
}

fn initialize_config(config: &Path) {
    let loaded = load_platform_config_from(config, Path::new("/")).unwrap();
    drop(
        open_compute_storage::PlatformStorage::bootstrap(
            &loaded.config.data,
            &open_compute_core::SystemClock,
        )
        .unwrap(),
    );
}

fn fixture() -> (
    TempDir,
    InstanceRegistry,
    InstanceRecord,
    PathBuf,
    PathBuf,
    PathBuf,
) {
    let temp = TempDir::new().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let data = base.join("data");
    let objects = base.join("external-objects");
    let config = write_config(&base.join("config"), &data, &objects);
    initialize_config(&config);
    let registry =
        InstanceRegistry::with_roots(base.join("registry/system"), base.join("registry/user"));
    let record = registry
        .register(
            &config.canonicalize().unwrap(),
            ServiceScope::User,
            SystemTime::now(),
        )
        .unwrap();
    (temp, registry, record, config, data, objects)
}

fn initialize_local_authority(config: &Path) {
    let loaded = load_platform_config_from(config, Path::new("/")).unwrap();
    let storage = open_compute_storage::PlatformStorage::bootstrap(
        &loaded.config.data,
        &open_compute_core::SystemClock,
    )
    .unwrap();
    let connected =
        crate::object_storage::connect_object_backend(&loaded.config, storage.identity()).unwrap();
    storage
        .bind_object_authority(
            connected.backend.kind(),
            &connected.backend.authority_sha256(),
        )
        .unwrap();
}

fn plan_from(record: &InstanceRecord) -> PurgePlan {
    let external_authority = match &record.object_authority {
        RegisteredObjectAuthority::Local => None,
        RegisteredObjectAuthority::S3 {
            endpoint, bucket, ..
        } => Some(format!("s3 endpoint={endpoint} bucket={bucket}")),
    };
    PurgePlan {
        record: record.clone(),
        config_path: record.config_path().to_owned(),
        data_dir: PathBuf::from(&record.data_path),
        external_authority,
    }
}

fn write_s3_config(root: &Path, data: &Path) -> PathBuf {
    fs::create_dir_all(root).unwrap();
    fs::create_dir_all(data).unwrap();
    fs::set_permissions(data, fs::Permissions::from_mode(0o700)).unwrap();
    let config = root.join("compute.toml");
    fs::write(
        &config,
        format!(
            r#"
[auth]
deployer_auth = {{ env = "PURGE_DEPLOYER" }}
read_only_auth = {{ env = "PURGE_READ_ONLY" }}

[data]
path = "{}"
master_key_file = "{}"

[storage]
backend = "s3"
endpoint = "https://s3.example.test"
region = "auto"
bucket = "purge-fixture"
force_path_style = true
access_key_id_env = "PURGE_ACCESS_KEY"
secret_access_key_env = "PURGE_SECRET_KEY"
prefix = "system/"

[cache]
max_bytes = 1048576
high_watermark_ratio = 0.9
low_watermark_ratio = 0.8
max_artifact_bytes = 65536
"#,
            data.display(),
            data.join("keys/master.key").display(),
        ),
    )
    .unwrap();
    config
}

#[derive(Debug)]
struct FailStatusManager;

impl ServiceManager for FailStatusManager {
    fn install(&self, _: ServiceScope, _: Option<&str>, _: &Path) -> Result<(), PlatformError> {
        Ok(())
    }

    fn enable(&self, _: ServiceScope) -> Result<(), PlatformError> {
        Ok(())
    }

    fn start(&self, _: ServiceScope) -> Result<(), PlatformError> {
        Ok(())
    }

    fn stop(&self, _: ServiceScope) -> Result<(), PlatformError> {
        Ok(())
    }

    fn restart(&self, _: ServiceScope) -> Result<(), PlatformError> {
        Ok(())
    }

    fn uninstall(&self, _: ServiceScope) -> Result<(), PlatformError> {
        Ok(())
    }

    fn is_active(&self, _: ServiceScope) -> Result<bool, PlatformError> {
        Err(PlatformError::new(
            ErrorCode::PlatformUnavailable,
            "test status failure",
        ))
    }

    fn logs(&self, _: ServiceScope, _: bool) -> Result<String, PlatformError> {
        Ok(String::new())
    }
}

#[derive(Debug)]
struct FailWriter;

impl Write for FailWriter {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::other("test output failure"))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
struct NeedleFailWriter {
    needle: &'static str,
    bytes: Vec<u8>,
}

impl NeedleFailWriter {
    fn new(needle: &'static str) -> Self {
        Self {
            needle,
            bytes: Vec::new(),
        }
    }
}

impl Write for NeedleFailWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if String::from_utf8_lossy(bytes).contains(self.needle) {
            return Err(io::Error::other("selected test output failure"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
struct FailReader;

impl io::Read for FailReader {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("test input failure"))
    }
}

impl BufRead for FailReader {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        Err(io::Error::other("test input failure"))
    }

    fn consume(&mut self, _: usize) {}
}

#[test]
fn dry_run_emits_exact_plan_without_mutation() {
    let (_temp, registry, record, config, data, objects) = fixture();
    let mut out = Vec::new();
    purge_records(
        std::slice::from_ref(&record),
        &registry,
        &FakeServiceManager::default(),
        false,
        true,
        &mut out,
    )
    .unwrap();
    let output = String::from_utf8(out).unwrap();
    assert!(output.contains("PURGE_PLAN"));
    assert!(output.contains(config.to_string_lossy().as_ref()));
    assert!(output.contains(data.to_string_lossy().as_ref()));
    assert!(!output.contains(objects.to_string_lossy().as_ref()));
    assert!(config.exists() && data.exists() && objects.exists());
    assert_eq!(registry.list_scope(ServiceScope::User).unwrap().len(), 1);
    if !io::stdin().is_terminal() {
        let error = purge_records(
            std::slice::from_ref(&record),
            &registry,
            &FakeServiceManager::default(),
            false,
            false,
            &mut Vec::new(),
        )
        .unwrap_err();
        assert_eq!(error.code(), ErrorCode::ConfigInvalid);
        assert!(config.exists() && data.exists() && objects.exists());
        assert_eq!(registry.list_scope(ServiceScope::User).unwrap().len(), 1);
    }
}

#[test]
fn purge_unregisters_and_deletes_only_resolved_local_state() {
    let (_temp, registry, record, config, data, objects) = fixture();
    initialize_local_authority(&config);
    fs::write(data.join("objects/object"), b"bytes").unwrap();
    let manager = FakeServiceManager::default();
    let mut out = Vec::new();
    purge_records(
        std::slice::from_ref(&record),
        &registry,
        &manager,
        true,
        false,
        &mut out,
    )
    .unwrap();
    assert!(!config.exists() && !data.exists() && objects.exists());
    assert!(registry.list_scope(ServiceScope::User).unwrap().is_empty());
    assert!(!manager.is_active(ServiceScope::User).unwrap());
    let output = String::from_utf8(out).unwrap();
    assert!(output.contains("INSTANCE_UNREGISTERED"));
    assert!(output.contains("PURGE_OK instances=1"));
}

#[test]
fn purge_rejects_active_scoped_daemon_without_mutation() {
    let (_temp, registry, record, config, data, _objects) = fixture();
    let manager = FakeServiceManager::default();
    manager.start(ServiceScope::User).unwrap();
    let error = purge_records(
        std::slice::from_ref(&record),
        &registry,
        &manager,
        true,
        false,
        &mut Vec::new(),
    )
    .unwrap_err();
    assert_eq!(error.code(), ErrorCode::InstanceRegistryInvalid);
    assert!(config.exists() && data.exists());
    assert_eq!(registry.list_scope(ServiceScope::User).unwrap().len(), 1);
}

#[test]
fn purge_never_touches_unconfigured_external_directory() {
    let (_temp, registry, record, config, data, objects) = fixture();
    fs::write(objects.join("unrelated"), b"retain").unwrap();
    let mut out = Vec::new();
    purge_records(
        std::slice::from_ref(&record),
        &registry,
        &FakeServiceManager::default(),
        true,
        false,
        &mut out,
    )
    .unwrap();
    assert!(!config.exists() && !data.exists());
    assert!(objects.join("unrelated").exists());
    assert!(!String::from_utf8(out).unwrap().contains("external-objects"));
}

#[test]
fn purge_refuses_symlink_anywhere_in_delete_tree() {
    let (temp, registry, record, config, data, objects) = fixture();
    std::os::unix::fs::symlink(temp.path().join("outside"), data.join("link")).unwrap();
    let err = purge_records(
        std::slice::from_ref(&record),
        &registry,
        &FakeServiceManager::default(),
        true,
        false,
        &mut Vec::new(),
    )
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::PathInvalid);
    assert!(config.exists() && data.exists() && objects.exists());
}

#[test]
fn selection_owned_filter_and_preserving_unregister_cover_exact_entry_points() {
    let (temp, registry, record, config, data, objects) = fixture();
    let selector: InstanceSelector = record.instance_id.parse().unwrap();
    assert_eq!(
        select_record(
            None,
            None,
            temp.path(),
            &registry,
            ServiceScope::User,
            &mut Vec::new()
        )
        .unwrap_err()
        .code(),
        ErrorCode::ConfigPathInvalid
    );
    assert_eq!(
        select_record(
            Some(&config),
            Some(&selector),
            temp.path(),
            &registry,
            ServiceScope::User,
            &mut Vec::new(),
        )
        .unwrap_err()
        .code(),
        ErrorCode::ConfigPathInvalid
    );
    assert_eq!(
        select_record(
            None,
            Some(&selector),
            temp.path(),
            &registry,
            ServiceScope::User,
            &mut Vec::new(),
        )
        .unwrap()
        .instance_id,
        record.instance_id
    );
    assert_eq!(
        select_record(
            Some(&config),
            None,
            temp.path(),
            &registry,
            ServiceScope::User,
            &mut Vec::new(),
        )
        .unwrap()
        .instance_id,
        record.instance_id
    );
    let other = write_config(
        &temp.path().join("other-config"),
        &temp.path().join("other-data"),
        &temp.path().join("other-objects"),
    );
    assert_eq!(
        select_record(
            Some(&other),
            None,
            temp.path(),
            &registry,
            ServiceScope::User,
            &mut Vec::new(),
        )
        .unwrap_err()
        .code(),
        ErrorCode::InstanceNotFound
    );
    run_selected_purge(
        None,
        Some(&selector),
        temp.path(),
        &registry,
        &FakeServiceManager::default(),
        ServiceScope::User,
        true,
        true,
        &mut Vec::new(),
    )
    .unwrap();

    let mut output = Vec::new();
    unregister_preserving_data(
        std::slice::from_ref(&record),
        &registry,
        &FakeServiceManager::default(),
        true,
        &mut output,
    )
    .unwrap();
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("UNINSTALL_RETAIN")
    );
    unregister_preserving_data(
        std::slice::from_ref(&record),
        &registry,
        &FakeServiceManager::default(),
        false,
        &mut Vec::new(),
    )
    .unwrap();
    assert!(registry.list_scope(ServiceScope::User).unwrap().is_empty());
    assert!(config.exists() && data.exists() && objects.exists());
}

#[test]
fn selected_purge_accepts_s3_state_and_retains_remote_authority() {
    let temp = TempDir::new().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let data = base.join("data");
    let config = write_s3_config(&base.join("config"), &data);
    initialize_config(&config);
    let registry =
        InstanceRegistry::with_roots(base.join("registry/system"), base.join("registry/user"));
    let record = registry
        .register(
            &config.canonicalize().unwrap(),
            ServiceScope::User,
            SystemTime::now(),
        )
        .unwrap();
    let selector: InstanceSelector = record.instance_id.parse().unwrap();
    let mut out = Vec::new();
    run_selected_purge(
        None,
        Some(&selector),
        &base,
        &registry,
        &FakeServiceManager::default(),
        ServiceScope::User,
        true,
        true,
        &mut out,
    )
    .unwrap();
    let output = String::from_utf8(out).unwrap();
    assert!(output.contains("PURGE_DRY_RUN_OK"));
    assert!(output.contains("s3 endpoint=https://s3.example.test"));
    assert!(output.contains("bucket=purge-fixture"));

    let mut out = Vec::new();
    purge_records(
        std::slice::from_ref(&record),
        &registry,
        &FakeServiceManager::default(),
        true,
        false,
        &mut out,
    )
    .unwrap();
    assert!(!data.exists() && !config.exists());
    assert!(
        String::from_utf8(out)
            .unwrap()
            .contains("delete external objects manually")
    );
}

#[test]
fn local_authority_and_lifecycle_plan_text_are_complete() {
    let temp = TempDir::new().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let data = base.join("data");
    let objects = data.join("objects");
    let config = write_config(&base.join("config"), &data, &objects);
    initialize_config(&config);
    let registry =
        InstanceRegistry::with_roots(base.join("registry/system"), base.join("registry/user"));
    let record = registry
        .register(
            &config.canonicalize().unwrap(),
            ServiceScope::User,
            SystemTime::now(),
        )
        .unwrap();
    let plans = build_plans(std::slice::from_ref(&record), &registry, true).unwrap();
    assert!(plans[0].external_authority.is_none());
    let mut all_fields = plan_from(&record);
    all_fields.external_authority = Some("s3 endpoint=https://example.test bucket=b".to_owned());
    let mut out = Vec::new();
    write_plan(&all_fields, "PLAN", &mut out).unwrap();
    let output = String::from_utf8(out).unwrap();
    assert!(!output.contains("PLAN_LOCAL_OBJECTS"));
    assert!(output.contains("PLAN_EXTERNAL_RETAINED s3"));
    assert_eq!(
        write_plan(&all_fields, "PLAN", &mut FailWriter)
            .unwrap_err()
            .code(),
        ErrorCode::Internal
    );
    assert_eq!(io_failed().code(), ErrorCode::Internal);
}

#[test]
fn purge_path_validation_rejects_ambiguous_targets_and_overlaps() {
    let (temp, _registry, record, config, data, _objects) = fixture();
    let base = temp.path().canonicalize().unwrap();
    let mut plan = plan_from(&record);
    plan.data_dir = PathBuf::from("/tmp/control\npath");
    assert_eq!(
        validate_printable_plan(&plan).unwrap_err().code(),
        ErrorCode::PathInvalid
    );
    plan.data_dir = data.clone();
    plan.external_authority = Some("s3 bucket=bad\nname".to_owned());
    assert_eq!(
        validate_printable_plan(&plan).unwrap_err().code(),
        ErrorCode::PathInvalid
    );

    for unsafe_path in [
        PathBuf::from("relative"),
        PathBuf::from("/"),
        base.join("parent/../child"),
    ] {
        let mut unsafe_plan = plan_from(&record);
        unsafe_plan.data_dir = unsafe_path;
        assert_eq!(
            validate_plan_paths(&unsafe_plan).unwrap_err().code(),
            ErrorCode::PathInvalid
        );
    }
    if let Some(home) = std::env::var_os("HOME") {
        let mut home_plan = plan_from(&record);
        home_plan.data_dir = PathBuf::from(home);
        assert_eq!(
            validate_plan_paths(&home_plan).unwrap_err().code(),
            ErrorCode::PathInvalid
        );
    }

    let target = base.join("symlink-target");
    fs::create_dir(&target).unwrap();
    let link = base.join("symlink-root");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let mut direct_link = plan_from(&record);
    direct_link.data_dir = link.clone();
    assert_eq!(
        validate_plan_paths(&direct_link).unwrap_err().code(),
        ErrorCode::PathInvalid
    );
    let mut ancestor_link = plan_from(&record);
    ancestor_link.data_dir = link.join("child");
    assert_eq!(
        validate_plan_paths(&ancestor_link).unwrap_err().code(),
        ErrorCode::PathInvalid
    );

    let hardlink = base.join("config-hardlink");
    fs::hard_link(&config, &hardlink).unwrap();
    assert_eq!(
        validate_plan_paths(&plan_from(&record)).unwrap_err().code(),
        ErrorCode::PathInvalid
    );
    fs::remove_file(hardlink).unwrap();
    let mut directory_config = plan_from(&record);
    directory_config.config_path = data.clone();
    assert_eq!(
        validate_plan_paths(&directory_config).unwrap_err().code(),
        ErrorCode::PathInvalid
    );
    let mut overlapping_config = plan_from(&record);
    overlapping_config.config_path = data.join("future-config");
    assert_eq!(
        validate_plan_paths(&overlapping_config).unwrap_err().code(),
        ErrorCode::PathInvalid
    );

    let mut nested = plan_from(&record);
    nested.record.instance_id.push('x');
    nested.data_dir = data.join("nested");
    assert_eq!(
        validate_no_overlaps(&[plan_from(&record), nested], &[], &[])
            .unwrap_err()
            .code(),
        ErrorCode::PathInvalid
    );
    let mut protected = record.clone();
    protected.instance_id.push('y');
    protected.data_path = data.join("objects").to_string_lossy().into_owned();
    assert_eq!(
        validate_no_overlaps(&[plan_from(&record)], std::slice::from_ref(&protected), &[])
            .unwrap_err()
            .code(),
        ErrorCode::PathInvalid
    );
    protected.data_path = base.join("protected-data").to_string_lossy().into_owned();
    protected.object_authority = RegisteredObjectAuthority::Local;
    assert!(validate_no_overlaps(&[plan_from(&record)], &[protected], &[]).is_ok());
    let mut s3_protected = record.clone();
    s3_protected.instance_id.push('z');
    s3_protected.data_path = base.join("s3-data").to_string_lossy().into_owned();
    s3_protected.object_authority = RegisteredObjectAuthority::S3 {
        endpoint: "https://s3.example.test".to_owned(),
        bucket: "protected".to_owned(),
        prefix: "system/".to_owned(),
        r2_prefix: "tenant/r2/".to_owned(),
    };
    assert!(validate_no_overlaps(&[plan_from(&record)], &[s3_protected], &[]).is_ok());
    assert!(paths_overlap(&data, &data.join("nested")));
    assert!(!paths_overlap(&data, &base.join("separate")));
}

#[test]
fn purge_tree_config_confirmation_and_remaining_helpers_cover_fail_closed_edges() {
    let (temp, _registry, record, config, data, objects) = fixture();
    let base = temp.path().canonicalize().unwrap();
    assert!(validate_delete_tree(&base.join("missing")).is_ok());
    let file = base.join("plain-file");
    fs::write(&file, b"x").unwrap();
    assert_eq!(
        validate_delete_tree(&file).unwrap_err().code(),
        ErrorCode::PathInvalid
    );
    let valid_tree = base.join("valid-tree/nested");
    fs::create_dir_all(&valid_tree).unwrap();
    fs::write(valid_tree.join("file"), b"x").unwrap();
    validate_delete_tree(&base.join("valid-tree")).unwrap();
    let linked = base.join("linked-tree");
    fs::create_dir(&linked).unwrap();
    let first = linked.join("first");
    fs::write(&first, b"x").unwrap();
    fs::hard_link(&first, linked.join("second")).unwrap();
    assert_eq!(
        validate_delete_tree(&linked).unwrap_err().code(),
        ErrorCode::PathInvalid
    );

    let plan = plan_from(&record);
    confirm(&[], false, false, &mut io::empty(), &mut Vec::new()).unwrap();
    confirm(
        std::slice::from_ref(&plan),
        true,
        false,
        &mut io::empty(),
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(
        confirm(
            std::slice::from_ref(&plan),
            false,
            false,
            &mut io::empty(),
            &mut Vec::new(),
        )
        .unwrap_err()
        .code(),
        ErrorCode::ConfigInvalid
    );
    let mut plain_plan = plan.clone();
    plain_plan.external_authority = None;
    let plain_confirmation = format!(
        "purge instance={} config={} data={}",
        plain_plan.record.instance_id,
        plain_plan.config_path.display(),
        plain_plan.data_dir.display()
    );
    confirm(
        std::slice::from_ref(&plain_plan),
        false,
        true,
        &mut io::Cursor::new(format!("{plain_confirmation}\n")),
        &mut Vec::new(),
    )
    .unwrap();
    let mut confirmation_plan = plan.clone();
    confirmation_plan.external_authority =
        Some("s3 endpoint=https://example.test bucket=b".to_owned());
    let expected = format!(
        "purge instance={} config={} data={} retained=s3 endpoint=https://example.test bucket=b",
        confirmation_plan.record.instance_id,
        confirmation_plan.config_path.display(),
        confirmation_plan.data_dir.display(),
    );
    let mut prompt = Vec::new();
    confirm(
        std::slice::from_ref(&confirmation_plan),
        false,
        true,
        &mut io::Cursor::new(format!("{expected}\n")),
        &mut prompt,
    )
    .unwrap();
    assert!(String::from_utf8(prompt).unwrap().contains(&expected));
    assert_eq!(
        confirm(
            std::slice::from_ref(&confirmation_plan),
            false,
            true,
            &mut io::Cursor::new("wrong\n"),
            &mut Vec::new(),
        )
        .unwrap_err()
        .code(),
        ErrorCode::ConfigInvalid
    );
    assert_eq!(
        confirm(
            std::slice::from_ref(&confirmation_plan),
            false,
            true,
            &mut io::Cursor::new(format!("{expected}\n")),
            &mut FailWriter,
        )
        .unwrap_err()
        .code(),
        ErrorCode::Internal
    );
    assert_eq!(
        confirm(
            std::slice::from_ref(&confirmation_plan),
            false,
            true,
            &mut FailReader,
            &mut Vec::new(),
        )
        .unwrap_err()
        .code(),
        ErrorCode::ConfigInvalid
    );
    let mut missing_config = plan.clone();
    missing_config.config_path = base.join("missing-config");
    let mut out = Vec::new();
    delete_config(&missing_config, &mut out).unwrap();
    let mut directory = plan.clone();
    directory.config_path = base.join("config-directory");
    fs::create_dir(&directory.config_path).unwrap();
    assert_eq!(
        delete_config(&directory, &mut Vec::new())
            .unwrap_err()
            .code(),
        ErrorCode::PathInvalid
    );
    assert!(remove_tree(&base.join("absent-tree")).is_ok());
    assert_eq!(
        remove_tree(&file).unwrap_err().code(),
        ErrorCode::PathInvalid
    );
    let removable = base.join("removable");
    fs::create_dir(&removable).unwrap();
    remove_tree(&removable).unwrap();

    let blocked = base.join("blocked");
    fs::create_dir(&blocked).unwrap();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
    assert_eq!(
        validate_no_symlink_ancestors(&blocked.join("child"))
            .unwrap_err()
            .code(),
        ErrorCode::PathInvalid
    );
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();

    let mut remaining = plan;
    remaining.external_authority = Some("s3 endpoint=https://example.test bucket=b".to_owned());
    let mut out = Vec::new();
    write_remaining(std::slice::from_ref(&remaining), &mut out).unwrap();
    let output = String::from_utf8(out).unwrap();
    assert!(output.contains(config.to_string_lossy().as_ref()));
    assert!(output.contains(data.to_string_lossy().as_ref()));
    assert!(!output.contains(objects.to_string_lossy().as_ref()));
    assert!(output.contains("s3 endpoint="));
    assert_eq!(
        write_remaining(&[remaining], &mut FailWriter)
            .unwrap_err()
            .code(),
        ErrorCode::Internal
    );
}

#[test]
fn purge_reports_service_status_failure_without_mutation() {
    let (_temp, registry, record, config, data, _objects) = fixture();
    let mut out = Vec::new();
    let error = purge_records(
        std::slice::from_ref(&record),
        &registry,
        &FailStatusManager,
        true,
        false,
        &mut out,
    )
    .unwrap_err();
    assert_eq!(error.code(), ErrorCode::PlatformUnavailable);
    assert!(String::from_utf8(out).unwrap().contains("PURGE_PLAN"));
    assert!(config.exists() && data.exists());

    assert_eq!(registry.list_scope(ServiceScope::User).unwrap().len(), 1);
}

#[test]
fn purge_output_failures_preserve_the_retry_boundary() {
    let (_temp, registry, record, config, data, _objects) = fixture();
    let error = purge_records(
        std::slice::from_ref(&record),
        &registry,
        &FakeServiceManager::default(),
        true,
        false,
        &mut NeedleFailWriter::new("INSTANCE_UNREGISTERED"),
    )
    .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Internal);
    assert!(config.exists());
    assert!(!data.exists());
    assert!(registry.list_scope(ServiceScope::User).unwrap().is_empty());

    let (_temp, registry, record, config, data, _objects) = fixture();
    let error = purge_records(
        std::slice::from_ref(&record),
        &registry,
        &FakeServiceManager::default(),
        true,
        false,
        &mut NeedleFailWriter::new("PURGE_OK"),
    )
    .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Internal);
    assert!(!config.exists() && !data.exists());
    assert!(registry.list_scope(ServiceScope::User).unwrap().is_empty());
}

#[test]
fn malformed_selected_record_fails_closed() {
    let (_temp, registry, record, config, data, _objects) = fixture();
    let mut malformed = record.clone();
    malformed.instance_id = "not valid".to_owned();
    let error = unregister_preserving_data(
        std::slice::from_ref(&malformed),
        &registry,
        &FakeServiceManager::default(),
        false,
        &mut Vec::new(),
    )
    .unwrap_err();
    assert_eq!(error.code(), ErrorCode::InstanceIdInvalid);
    assert!(config.exists() && data.exists());
    assert_eq!(registry.list_scope(ServiceScope::User).unwrap().len(), 1);
}

fn named_config(root: &Path, data: &Path, objects: &Path, name: &str) -> PathBuf {
    let config = write_config(root, data, objects);
    let mut parsed: open_compute_core::PlatformConfig =
        toml::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
    parsed.instance.name = Some(name.parse().unwrap());
    fs::write(&config, toml::to_string_pretty(&parsed).unwrap()).unwrap();
    config
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dual_instance_purge_diagnoses_missing_data_without_mutation() {
    let temp = tempfile::Builder::new()
        .prefix("purge-stale-")
        .tempdir_in("/tmp")
        .unwrap();
    let base = temp.path().canonicalize().unwrap();
    let registry =
        InstanceRegistry::with_roots(base.join("registry/system"), base.join("registry/user"));
    let healthy_data = base.join("healthy-data");
    let healthy_config = named_config(
        &base.join("healthy-cfg"),
        &healthy_data,
        &base.join("healthy-objects"),
        "healthy",
    );
    initialize_config(&healthy_config);
    let stale_data = base.join("stale-data");
    let stale_config = named_config(
        &base.join("stale-cfg"),
        &stale_data,
        &base.join("stale-objects"),
        "stale",
    );
    initialize_config(&stale_config);
    let healthy = registry
        .register(
            &healthy_config.canonicalize().unwrap(),
            ServiceScope::User,
            SystemTime::now(),
        )
        .unwrap();
    let stale = registry
        .register(
            &stale_config.canonicalize().unwrap(),
            ServiceScope::User,
            SystemTime::now(),
        )
        .unwrap();
    let stale_id: InstanceSelector = stale.instance_id.parse().unwrap();
    let stale_name: InstanceSelector = "stale".parse().unwrap();
    fs::remove_file(stale_data.join("control.sqlite")).unwrap();

    let expected_cmd = stale_unregister_command(ServiceScope::User, stale.config_path());
    let manifest_before =
        fs::read_to_string(registry.root_for(ServiceScope::User).join("ocd.toml")).unwrap();
    let manager = FakeServiceManager::default();

    for dry_run in [true, false] {
        for (cfg, sel) in [
            (None, Some(&stale_name)),
            (Some(stale_config.as_path()), None),
            (None, Some(&stale_id)),
        ] {
            let mut diag = Vec::new();
            let error = run_selected_purge(
                cfg,
                sel,
                &base,
                &registry,
                &manager,
                ServiceScope::User,
                true,
                dry_run,
                &mut diag,
            )
            .unwrap_err();
            let diag = String::from_utf8(diag).unwrap();
            assert_eq!(error.code(), ErrorCode::InstanceRegistryInvalid);
            assert!(diag.contains(&stale.canonical_config_path));
            assert!(diag.contains(&stale.data_path));
            assert!(diag.contains(&expected_cmd));
        }
    }
    assert!(healthy_config.exists() && healthy_data.join("control.sqlite").exists());
    assert!(stale_config.exists() && stale_data.exists());
    assert_eq!(
        fs::read_to_string(registry.root_for(ServiceScope::User).join("ocd.toml")).unwrap(),
        manifest_before
    );

    // With a running daemon exposing the stale runtime's config path, selecting by ID names it exactly.
    let healthy_id = healthy.instance_id().unwrap();
    let (api, _commands) = crate::run::daemon_control::DaemonApi::channel(
        &[healthy, stale.clone()],
        vec![
            crate::run::daemon_control::RegisteredTokens {
                instance_id: healthy_id,
                deployer: open_compute_core::SecretString::new("d1"),
                read_only: open_compute_core::SecretString::new("r1"),
            },
            crate::run::daemon_control::RegisteredTokens {
                instance_id: stale.instance_id().unwrap(),
                deployer: open_compute_core::SecretString::new("d2"),
                read_only: open_compute_core::SecretString::new("r2"),
            },
        ],
        open_compute_core::SecretString::new("admin"),
    )
    .unwrap();
    let root = registry.root_for(ServiceScope::User);
    let socket = crate::run::daemon_control::DaemonSocket::bind(root).unwrap();
    let (stop, receiver) = tokio::sync::watch::channel(false);
    let server = tokio::spawn(socket.serve(api, receiver));
    let mut diag = Vec::new();
    let error = select_record(
        None,
        Some(&stale_id),
        &base,
        &registry,
        ServiceScope::User,
        &mut diag,
    )
    .unwrap_err();
    let diag = String::from_utf8(diag).unwrap();
    assert_eq!(error.code(), ErrorCode::InstanceRegistryInvalid);
    assert!(diag.contains(&stale.canonical_config_path));
    assert!(diag.contains(&stale.data_path));
    assert!(diag.contains(&expected_cmd));
    stop.send(true).unwrap();
    server.await.unwrap().unwrap();
}

#[test]
fn dual_instance_purge_allows_non_overlapping_healthy_and_blocks_overlap_or_ambiguity() {
    let temp = TempDir::new().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let registry =
        InstanceRegistry::with_roots(base.join("registry/system"), base.join("registry/user"));
    let healthy_data = base.join("healthy-data");
    let healthy_config = named_config(
        &base.join("healthy-cfg"),
        &healthy_data,
        &base.join("healthy-objects"),
        "healthy",
    );
    initialize_config(&healthy_config);
    let stale_data = base.join("stale-data");
    let stale_config = named_config(
        &base.join("stale-cfg"),
        &stale_data,
        &base.join("stale-objects"),
        "stale",
    );
    initialize_config(&stale_config);
    let healthy = registry
        .register(
            &healthy_config.canonicalize().unwrap(),
            ServiceScope::User,
            SystemTime::now(),
        )
        .unwrap();
    let stale = registry
        .register(
            &stale_config.canonicalize().unwrap(),
            ServiceScope::User,
            SystemTime::now(),
        )
        .unwrap();
    fs::remove_file(stale_data.join("control.sqlite")).unwrap();

    // Overlapping missing-data sibling must block destructive purge.
    let mut overlap_cfg: open_compute_core::PlatformConfig =
        toml::from_str(&fs::read_to_string(&stale_config).unwrap()).unwrap();
    overlap_cfg.data.path = healthy_data.join("nested");
    overlap_cfg.data.master_key_file = healthy_data.join("nested/keys/master.key");
    fs::write(&stale_config, toml::to_string_pretty(&overlap_cfg).unwrap()).unwrap();
    let healthy_sel: InstanceSelector = "healthy".parse().unwrap();
    assert_eq!(
        run_selected_purge(
            None,
            Some(&healthy_sel),
            &base,
            &registry,
            &FakeServiceManager::default(),
            ServiceScope::User,
            true,
            false,
            &mut Vec::new(),
        )
        .unwrap_err()
        .code(),
        ErrorCode::PathInvalid
    );
    assert!(healthy_config.exists() && healthy_data.join("control.sqlite").exists());

    // Restore non-overlapping stale path, then test mismatched identity rejection.
    overlap_cfg.data.path = stale_data.clone();
    overlap_cfg.data.master_key_file = stale_data.join("keys/master.key");
    fs::write(&stale_config, toml::to_string_pretty(&overlap_cfg).unwrap()).unwrap();
    let mut mismatched = healthy.clone();
    mismatched.instance_id = stale.instance_id.clone();
    assert_eq!(
        build_plans(std::slice::from_ref(&mismatched), &registry, true)
            .unwrap_err()
            .code(),
        ErrorCode::InstanceRegistryInvalid
    );

    // Non-overlapping healthy sibling purges cleanly while leaving stale config and manifest entry intact.
    run_selected_purge(
        None,
        Some(&healthy_sel),
        &base,
        &registry,
        &FakeServiceManager::default(),
        ServiceScope::User,
        true,
        true,
        &mut Vec::new(),
    )
    .unwrap();
    run_selected_purge(
        None,
        Some(&healthy_sel),
        &base,
        &registry,
        &FakeServiceManager::default(),
        ServiceScope::User,
        true,
        false,
        &mut Vec::new(),
    )
    .unwrap();
    assert!(!healthy_config.exists() && !healthy_data.exists());
    assert!(stale_config.exists());
    let remaining = registry.inspect_scope_entries(ServiceScope::User).unwrap();
    assert_eq!(remaining.len(), 1);
    assert!(matches!(
        &remaining[0],
        RegisteredEntryInspection::MissingData { config_path, .. } if config_path == stale.config_path()
    ));
}

#[test]
fn purge_rejects_case_variant_overlapping_roots() {
    let (_temp, _registry, record, _config, _data, _objects) = fixture();
    let temp = TempDir::new().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let probe = base.join("CaseProbe");
    fs::create_dir(&probe).unwrap();
    let probe_file = open_compute_host::open_dir_nofollow(&probe).unwrap();
    let probe_id = open_compute_host::file_identity(&probe_file).unwrap();
    let case_insensitive = open_compute_host::open_dir_nofollow(&base.join("caseprobe"))
        .and_then(|file| open_compute_host::file_identity(&file))
        .is_ok_and(|id| id == probe_id);

    let upper = base.join("Data");
    fs::create_dir(&upper).unwrap();
    let lower_nested = base.join("data/nested");

    assert_eq!(paths_overlap(&upper, &lower_nested), case_insensitive);
    assert_eq!(
        paths_overlap(&base.join("MissingCafé"), &base.join("missingcafé/nested")),
        case_insensitive
    );

    let mut left = plan_from(&record);
    left.data_dir = upper;
    let mut right = plan_from(&record);
    right.record.instance_id.push('x');
    right.data_dir = lower_nested;
    if case_insensitive {
        assert_eq!(
            validate_no_overlaps(&[left, right], &[], &[])
                .unwrap_err()
                .code(),
            ErrorCode::PathInvalid
        );
    } else {
        assert!(validate_no_overlaps(&[left, right], &[], &[]).is_ok());
    }
}

#[test]
fn purge_empty_scope_and_invalid_or_ambiguous_selections_fail_closed() {
    let temp = TempDir::new().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let registry =
        InstanceRegistry::with_roots(base.join("registry/system"), base.join("registry/user"));
    let manager = FakeServiceManager::default();

    // Empty purge succeeds cleanly with instances=0.
    let mut empty_out = Vec::new();
    purge_records(&[], &registry, &manager, true, false, &mut empty_out).unwrap();
    assert!(
        String::from_utf8(empty_out)
            .unwrap()
            .contains("PURGE_OK instances=0")
    );

    // Empty offline_guards fails closed.
    assert_eq!(
        offline_guards(&[], &registry, &manager)
            .err()
            .expect("expected instance not found error")
            .code(),
        ErrorCode::InstanceNotFound
    );

    // Unknown selector on empty registry returns InstanceNotFound.
    let missing_sel: InstanceSelector = "missing-name".parse().unwrap();
    assert_eq!(
        select_record(
            None,
            Some(&missing_sel),
            &base,
            &registry,
            ServiceScope::User,
            &mut Vec::new()
        )
        .unwrap_err()
        .code(),
        ErrorCode::InstanceNotFound
    );

    // Write failure on unregister_preserving_data.
    let healthy_data = base.join("healthy-data");
    let healthy_config = named_config(
        &base.join("healthy-cfg"),
        &healthy_data,
        &base.join("healthy-objects"),
        "shared-name",
    );
    initialize_config(&healthy_config);
    let healthy = registry
        .register(
            &healthy_config.canonicalize().unwrap(),
            ServiceScope::User,
            SystemTime::now(),
        )
        .unwrap();
    assert_eq!(
        unregister_preserving_data(
            std::slice::from_ref(&healthy),
            &registry,
            &manager,
            false,
            &mut NeedleFailWriter::new("INSTANCE_UNREGISTERED"),
        )
        .unwrap_err()
        .code(),
        ErrorCode::Internal
    );

    // Re-register healthy and add a second record in System scope to reject cross-scope purge.
    let healthy = registry
        .register(
            &healthy_config.canonicalize().unwrap(),
            ServiceScope::User,
            SystemTime::now(),
        )
        .unwrap();
    let sys_data = base.join("sys-data");
    let sys_config = named_config(
        &base.join("sys-cfg"),
        &sys_data,
        &base.join("sys-objects"),
        "sys-name",
    );
    initialize_config(&sys_config);
    let sys_record = registry
        .register(
            &sys_config.canonicalize().unwrap(),
            ServiceScope::System,
            SystemTime::now(),
        )
        .unwrap();
    assert_eq!(
        build_plans(&[healthy.clone(), sys_record], &registry, false)
            .unwrap_err()
            .code(),
        ErrorCode::InstanceRegistryInvalid
    );

    // write_plan output failure on external_authority line.
    let mut ext_plan = plan_from(&healthy);
    ext_plan.external_authority = Some("s3 endpoint=https://example.test bucket=b".to_owned());
    assert_eq!(
        write_plan(
            &ext_plan,
            "PLAN",
            &mut NeedleFailWriter::new("EXTERNAL_RETAINED")
        )
        .unwrap_err()
        .code(),
        ErrorCode::Internal
    );

    // offline_guards rejects a locked instance data directory.
    let held_lock = InspectLock::try_acquire(&healthy_data.join("platform.lock"))
        .unwrap()
        .unwrap();
    assert_eq!(
        offline_guards(&[plan_from(&healthy)], &registry, &manager)
            .err()
            .expect("expected instance registry invalid error")
            .code(),
        ErrorCode::InstanceRegistryInvalid
    );
    drop(held_lock);

    // Missing-data siblings: register both before deleting control.sqlite so sibling checks pass.
    let missing1_data = base.join("missing1-data");
    let missing1_config = named_config(
        &base.join("missing1-cfg"),
        &missing1_data,
        &base.join("missing1-objects"),
        "temp-name-1",
    );
    initialize_config(&missing1_config);
    registry
        .register(
            &missing1_config.canonicalize().unwrap(),
            ServiceScope::User,
            SystemTime::now(),
        )
        .unwrap();
    let missing2_data = base.join("missing2-data");
    let missing2_config = named_config(
        &base.join("missing2-cfg"),
        &missing2_data,
        &base.join("missing2-objects"),
        "temp-name-2",
    );
    initialize_config(&missing2_config);
    registry
        .register(
            &missing2_config.canonicalize().unwrap(),
            ServiceScope::User,
            SystemTime::now(),
        )
        .unwrap();
    fs::remove_file(missing1_data.join("control.sqlite")).unwrap();
    let mut m1_parsed: open_compute_core::PlatformConfig =
        toml::from_str(&fs::read_to_string(&missing1_config).unwrap()).unwrap();
    m1_parsed.instance.name = Some("shared-name".parse().unwrap());
    fs::write(
        &missing1_config,
        toml::to_string_pretty(&m1_parsed).unwrap(),
    )
    .unwrap();
    let shared_sel: InstanceSelector = "shared-name".parse().unwrap();
    assert_eq!(
        select_record(
            None,
            Some(&shared_sel),
            &base,
            &registry,
            ServiceScope::User,
            &mut Vec::new()
        )
        .unwrap_err()
        .code(),
        ErrorCode::InstanceRegistryInvalid
    );

    // Output failure when reporting unverified missing-data entries.
    let other_sel: InstanceSelector = "unrelated-name".parse().unwrap();
    assert_eq!(
        select_record(
            None,
            Some(&other_sel),
            &base,
            &registry,
            ServiceScope::User,
            &mut NeedleFailWriter::new("INSTANCE_DATA_MISSING"),
        )
        .unwrap_err()
        .code(),
        ErrorCode::Internal
    );

    // Two missing-data entries sharing a selector fail closed.
    fs::remove_file(missing2_data.join("control.sqlite")).unwrap();
    let mut m2_parsed: open_compute_core::PlatformConfig =
        toml::from_str(&fs::read_to_string(&missing2_config).unwrap()).unwrap();
    m2_parsed.instance.name = Some("dup-missing".parse().unwrap());
    fs::write(
        &missing2_config,
        toml::to_string_pretty(&m2_parsed).unwrap(),
    )
    .unwrap();
    m1_parsed.instance.name = Some("dup-missing".parse().unwrap());
    fs::write(
        &missing1_config,
        toml::to_string_pretty(&m1_parsed).unwrap(),
    )
    .unwrap();
    let dup_sel: InstanceSelector = "dup-missing".parse().unwrap();
    assert_eq!(
        select_record(
            None,
            Some(&dup_sel),
            &base,
            &registry,
            ServiceScope::User,
            &mut Vec::new()
        )
        .unwrap_err()
        .code(),
        ErrorCode::InstanceRegistryInvalid
    );
}

#[test]
fn purge_handles_invalid_manifest_entries_and_permission_failures() {
    let temp = TempDir::new().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let registry =
        InstanceRegistry::with_roots(base.join("registry/system"), base.join("registry/user"));
    let manager = FakeServiceManager::default();

    let healthy_data = base.join("healthy-data");
    let healthy_config = named_config(
        &base.join("healthy-cfg"),
        &healthy_data,
        &base.join("healthy-objects"),
        "healthy-one",
    );
    initialize_config(&healthy_config);
    let healthy = registry
        .register(
            &healthy_config.canonicalize().unwrap(),
            ServiceScope::User,
            SystemTime::now(),
        )
        .unwrap();

    let invalid_data = base.join("invalid-data");
    let invalid_config = named_config(
        &base.join("invalid-cfg"),
        &invalid_data,
        &base.join("invalid-objects"),
        "invalid-one",
    );
    initialize_config(&invalid_config);
    registry
        .register(
            &invalid_config.canonicalize().unwrap(),
            ServiceScope::User,
            SystemTime::now(),
        )
        .unwrap();
    fs::write(&invalid_config, b"not valid toml").unwrap();

    // Invalid sibling entry surfaces across select_record (by selector and exact path) and build_plans.
    let unknown_sel: InstanceSelector = "no-such-instance".parse().unwrap();
    assert_eq!(
        select_record(
            None,
            Some(&unknown_sel),
            &base,
            &registry,
            ServiceScope::User,
            &mut Vec::new()
        )
        .unwrap_err()
        .code(),
        ErrorCode::InstanceRegistryInvalid
    );
    assert!(
        select_record(
            Some(&invalid_config),
            None,
            &base,
            &registry,
            ServiceScope::User,
            &mut Vec::new()
        )
        .is_err()
    );
    assert_eq!(
        build_plans(std::slice::from_ref(&healthy), &registry, true)
            .unwrap_err()
            .code(),
        ErrorCode::InstanceRegistryInvalid
    );

    // Unreadable tree roots trigger symlink_metadata and read_dir errors in validate_delete_tree.
    let locked_parent = base.join("locked-parent");
    fs::create_dir(&locked_parent).unwrap();
    fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o000)).unwrap();
    assert_eq!(
        validate_delete_tree(&locked_parent.join("child"))
            .unwrap_err()
            .code(),
        ErrorCode::PathInvalid
    );
    assert_eq!(
        validate_delete_tree(&locked_parent).unwrap_err().code(),
        ErrorCode::PathInvalid
    );
    fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o700)).unwrap();

    // Remove invalid sibling so purge_records can proceed to delete_state_roots and delete_config failures.
    let clean_registry =
        InstanceRegistry::with_roots(base.join("clean/system"), base.join("clean/user"));
    let ro_data = base.join("ro-data");
    let ro_cfg_dir = base.join("ro-cfg");
    let ro_config = named_config(&ro_cfg_dir, &ro_data, &base.join("ro-objects"), "ro-one");
    initialize_config(&ro_config);
    let ro_record = clean_registry
        .register(
            &ro_config.canonicalize().unwrap(),
            ServiceScope::User,
            SystemTime::now(),
        )
        .unwrap();
    let ro_sub = ro_data.join("readonly-sub");
    fs::create_dir(&ro_sub).unwrap();
    fs::write(ro_sub.join("file"), b"data").unwrap();
    fs::set_permissions(&ro_sub, fs::Permissions::from_mode(0o555)).unwrap();
    let mut ro_out = Vec::new();
    let ro_err = purge_records(
        std::slice::from_ref(&ro_record),
        &clean_registry,
        &manager,
        true,
        false,
        &mut ro_out,
    )
    .unwrap_err();
    fs::set_permissions(&ro_sub, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(ro_err.code(), ErrorCode::PathInvalid);
    assert!(String::from_utf8(ro_out).unwrap().contains("PURGE_REMAINS"));

    // Read-only config directory fails delete_config after unregister and emits PURGE_REMAINS.
    let cfg_registry =
        InstanceRegistry::with_roots(base.join("cfg-reg/system"), base.join("cfg-reg/user"));
    let cfg_fail_data = base.join("cfg-fail-data");
    let cfg_fail_dir = base.join("cfg-fail-dir");
    let cfg_fail_path = named_config(
        &cfg_fail_dir,
        &cfg_fail_data,
        &base.join("cfg-fail-objects"),
        "cfg-fail",
    );
    initialize_config(&cfg_fail_path);
    let cfg_fail_record = cfg_registry
        .register(
            &cfg_fail_path.canonicalize().unwrap(),
            ServiceScope::User,
            SystemTime::now(),
        )
        .unwrap();
    fs::set_permissions(&cfg_fail_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let mut cfg_out = Vec::new();
    let cfg_err = purge_records(
        std::slice::from_ref(&cfg_fail_record),
        &cfg_registry,
        &manager,
        true,
        false,
        &mut cfg_out,
    )
    .unwrap_err();
    fs::set_permissions(&cfg_fail_dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(cfg_err.code(), ErrorCode::PathInvalid);
    assert!(
        String::from_utf8(cfg_out)
            .unwrap()
            .contains("PURGE_REMAINS")
    );
}
