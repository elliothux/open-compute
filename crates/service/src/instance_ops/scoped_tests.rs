use super::*;
use crate::run::daemon_control::{ControlRequest, DaemonApi, DaemonSocket, RegisteredTokens};
use crate::service_manager::SystemdManager;
use open_compute_core::{InstanceSelector, SecretString};
use std::os::unix::fs::PermissionsExt;
use std::time::SystemTime;
use tokio::sync::watch;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_cli_lifecycle_uses_one_daemon_socket_and_preserves_data() {
    let temp = tempfile::Builder::new()
        .prefix("scoped-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = temp.path().join("ocd");
    let registry = InstanceRegistry::with_roots(temp.path().join("system"), root.clone());
    let config = temp.path().join("compute.toml");
    let data = temp.path().join("data");
    crate::setup::create_instance(&root, ServiceScope::User, &config, &data, None).unwrap();
    let record = registry
        .register(&config, ServiceScope::User, SystemTime::now())
        .unwrap();
    let id = record.instance_id().unwrap();
    let selector = InstanceSelector::from(id);
    let (api, mut commands) = DaemonApi::channel(
        std::slice::from_ref(&record),
        vec![RegisteredTokens {
            instance_id: id,
            deployer: SecretString::new("deployer"),
            read_only: SecretString::new("reader"),
        }],
        SecretString::new("admin"),
    )
    .unwrap();
    let socket = DaemonSocket::bind(&root).unwrap();
    let (stop, receiver) = watch::channel(false);
    let server = tokio::spawn(socket.serve(api.clone(), receiver));
    let daemon_api = api.clone();
    let daemon_registry = registry.clone();
    let handler = tokio::spawn(async move {
        for _ in 0..5 {
            let command = commands.recv().await.unwrap();
            let result = match command.request {
                ControlRequest::Start { instance_id } => {
                    daemon_api.mark(&instance_id, "running", None)
                }
                ControlRequest::Stop { instance_id } => {
                    daemon_api.mark(&instance_id, "stopped", None)
                }
                ControlRequest::Remove { instance_id } => {
                    daemon_registry.remove_record(&record)?;
                    daemon_api.remove(&instance_id)
                }
                _ => panic!("unexpected lifecycle request"),
            };
            command.reply.send(result.map(|()| None)).unwrap();
        }
        Ok::<(), PlatformError>(())
    });
    let mut output = Vec::new();
    manage_registered_instance(
        &registry,
        ServiceScope::User,
        &selector,
        ScopedInstanceAction::Start,
        &mut output,
    )
    .await
    .unwrap();
    manage_registered_instance(
        &registry,
        ServiceScope::User,
        &selector,
        ScopedInstanceAction::Restart,
        &mut output,
    )
    .await
    .unwrap();
    remove_registered_instance(&registry, ServiceScope::User, &selector, &mut output)
        .await
        .unwrap();
    handler.await.unwrap().unwrap();
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("INSTANCE_STARTED"));
    assert!(output.contains("INSTANCE_RESTARTED"));
    assert!(output.contains("INSTANCE_REMOVED"));
    assert!(registry.list_scope(ServiceScope::User).unwrap().is_empty());
    assert!(config.exists() && data.join("control.sqlite").exists());
    stop.send(true).unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn online_setup_uses_explicit_data_path_without_scanning_instances() {
    let temp = tempfile::Builder::new()
        .prefix("scoped-setup-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = temp.path().join("ocd");
    std::fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let registry = InstanceRegistry::with_roots(temp.path().join("system"), root.clone());
    let config = root.join("instances/alpha/compute.toml");
    let data = root.join("instances/alpha/state");
    let pending_config = root.join("instances/beta/compute.toml");
    let pending_data = root.join("instances/beta/state");
    crate::setup::create_instance(
        &root,
        ServiceScope::User,
        &pending_config,
        &pending_data,
        None,
    )
    .unwrap();
    assert!(registry.list_scope(ServiceScope::User).unwrap().is_empty());
    let (api, mut commands) = DaemonApi::channel(&[], vec![], SecretString::new("admin")).unwrap();
    let socket = DaemonSocket::bind(&root).unwrap();
    let (stop, receiver) = watch::channel(false);
    let server = tokio::spawn(socket.serve(api.clone(), receiver));
    assert_eq!(
        setup_instance(
            &registry,
            ServiceScope::User,
            Some(&root.join("instances/gamma/compute.toml")),
            None,
            None,
            false,
            false,
            false,
            temp.path(),
            &mut Vec::new(),
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::ConfigInvalid
    );
    assert_eq!(
        setup_instance(
            &registry,
            ServiceScope::User,
            Some(&root.join("instances/gamma/compute.toml")),
            None,
            Some(&root.join("gateway/forbidden")),
            true,
            false,
            false,
            temp.path(),
            &mut Vec::new(),
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::PathInvalid
    );
    assert!(!root.join("instances/gamma").exists());
    let daemon_registry = registry.clone();
    let daemon_api = api.clone();
    let daemon_root = root.clone();
    let handler = tokio::spawn(async move {
        for _ in 0..2 {
            let command = commands.recv().await.unwrap();
            let result = match command.request {
                ControlRequest::Create {
                    config_path,
                    data_dir,
                    name,
                    autostart,
                    start,
                } => {
                    assert_eq!(config_path, config);
                    assert_eq!(data_dir, data);
                    assert_eq!(name.unwrap().as_str(), "alpha");
                    assert!(autostart);
                    assert!(!start);
                    crate::setup::create_instance(
                        &daemon_root,
                        ServiceScope::User,
                        &config_path,
                        &data_dir,
                        None,
                    )?;
                    let record = daemon_registry.register(
                        &config_path,
                        ServiceScope::User,
                        SystemTime::now(),
                    )?;
                    daemon_api.insert(
                        &record,
                        RegisteredTokens {
                            instance_id: record.instance_id()?,
                            deployer: SecretString::new("deployer"),
                            read_only: SecretString::new("reader"),
                        },
                    )
                }
                ControlRequest::Add { config_path } => {
                    assert_eq!(config_path, pending_config);
                    let record = daemon_registry.register(
                        &config_path,
                        ServiceScope::User,
                        SystemTime::now(),
                    )?;
                    let id = record.instance_id()?;
                    daemon_api.insert(
                        &record,
                        RegisteredTokens {
                            instance_id: id,
                            deployer: SecretString::new("deployer-beta"),
                            read_only: SecretString::new("reader-beta"),
                        },
                    )?;
                    daemon_api.mark(&id, "running", None)
                }
                _ => panic!("unexpected setup request"),
            };
            command.reply.send(result.map(|()| None)).unwrap();
        }
        Ok::<(), PlatformError>(())
    });
    let mut output = Vec::new();
    setup_instance(
        &registry,
        ServiceScope::User,
        None,
        Some(&"alpha".parse().unwrap()),
        Some(&root.join("instances/alpha/state")),
        true,
        true,
        false,
        temp.path(),
        &mut output,
    )
    .await
    .unwrap();
    let record = registry
        .list_scope(ServiceScope::User)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        record.data_path,
        root.join("instances/alpha/state").to_string_lossy()
    );
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("INSTANCE_CREATED")
    );
    let mut added = Vec::new();
    add_registered_instance(
        &registry,
        ServiceScope::User,
        &root.join("instances/beta/compute.toml"),
        temp.path(),
        &mut added,
    )
    .await
    .unwrap();
    handler.await.unwrap().unwrap();
    assert_eq!(registry.list_scope(ServiceScope::User).unwrap().len(), 2);
    assert!(String::from_utf8(added).unwrap().contains("INSTANCE_ADDED"));
    stop.send(true).unwrap();
    server.await.unwrap().unwrap();
}

#[test]
fn stopped_scoped_daemon_requires_both_service_and_socket_to_be_inactive() {
    let temp = tempfile::tempdir().unwrap();
    let registry =
        InstanceRegistry::with_roots(temp.path().join("system"), temp.path().join("user"));
    let manager = SystemdManager {
        unit_root: Some(temp.path().join("units")),
    };
    wait_scoped_daemon_state(&registry, &manager, ServiceScope::User, false).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_cli_fails_closed_on_daemon_rejection_and_failed_runtime() {
    let temp = tempfile::Builder::new()
        .prefix("scoped-errors-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = temp.path().join("ocd");
    let registry = InstanceRegistry::with_roots(temp.path().join("system"), root.clone());
    let config = temp.path().join("compute.toml");
    let data = temp.path().join("data");
    crate::setup::create_instance(&root, ServiceScope::User, &config, &data, None).unwrap();
    let record = registry
        .register(&config, ServiceScope::User, SystemTime::now())
        .unwrap();
    let id = record.instance_id().unwrap();
    let selector = InstanceSelector::from(id);
    let (api, mut commands) = DaemonApi::channel(
        &[record],
        vec![RegisteredTokens {
            instance_id: id,
            deployer: SecretString::new("deployer"),
            read_only: SecretString::new("reader"),
        }],
        SecretString::new("admin"),
    )
    .unwrap();
    let socket = DaemonSocket::bind(&root).unwrap();
    let (stop, receiver) = watch::channel(false);
    let server = tokio::spawn(socket.serve(api.clone(), receiver));
    let daemon_api = api.clone();
    let handler = tokio::spawn(async move {
        for attempt in 0..2 {
            let command = commands.recv().await.unwrap();
            assert!(matches!(command.request, ControlRequest::Start { .. }));
            let result = if attempt == 0 {
                Err(PlatformError::new(ErrorCode::SecretRefInvalid, "rejected"))
            } else {
                daemon_api.mark(&id, "failed", Some(ErrorCode::RuntimeUnavailable))?;
                Ok(None)
            };
            command.reply.send(result).unwrap();
        }
        Ok::<(), PlatformError>(())
    });
    for code in [ErrorCode::SecretRefInvalid, ErrorCode::RuntimeUnavailable] {
        assert_eq!(
            manage_registered_instance(
                &registry,
                ServiceScope::User,
                &selector,
                ScopedInstanceAction::Start,
                &mut Vec::new(),
            )
            .await
            .unwrap_err()
            .code(),
            code
        );
    }
    handler.await.unwrap().unwrap();
    api.remove(&id).unwrap();
    assert_eq!(
        remove_registered_instance(&registry, ServiceScope::User, &selector, &mut Vec::new())
            .await
            .unwrap_err()
            .code(),
        ErrorCode::InstanceNotFound
    );
    assert!(config.exists() && data.join("control.sqlite").exists());
    stop.send(true).unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dual_instance_online_remove_by_config_stops_stale_and_preserves_healthy_sibling() {
    let temp = tempfile::Builder::new()
        .prefix("scoped-stale-on-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = temp.path().join("ocd");
    let registry = InstanceRegistry::with_roots(temp.path().join("system"), root.clone());
    let healthy_config = temp.path().join("healthy.toml");
    let healthy_data = temp.path().join("healthy-data");
    let stale_config = temp.path().join("stale.toml");
    let stale_data = temp.path().join("stale-data");
    let healthy_name = "healthy".parse().unwrap();
    let stale_name = "stale".parse().unwrap();
    crate::setup::create_instance(
        &root,
        ServiceScope::User,
        &healthy_config,
        &healthy_data,
        Some(&healthy_name),
    )
    .unwrap();
    crate::setup::create_instance(
        &root,
        ServiceScope::User,
        &stale_config,
        &stale_data,
        Some(&stale_name),
    )
    .unwrap();
    let healthy = registry
        .register(&healthy_config, ServiceScope::User, SystemTime::now())
        .unwrap();
    let stale = registry
        .register(&stale_config, ServiceScope::User, SystemTime::now())
        .unwrap();
    let healthy_id = healthy.instance_id().unwrap();
    let stale_id = stale.instance_id().unwrap();
    std::fs::remove_file(stale_data.join("control.sqlite")).unwrap();

    let (api, mut commands) = DaemonApi::channel(
        &[healthy.clone(), stale.clone()],
        vec![
            RegisteredTokens {
                instance_id: healthy_id,
                deployer: SecretString::new("d1"),
                read_only: SecretString::new("r1"),
            },
            RegisteredTokens {
                instance_id: stale_id,
                deployer: SecretString::new("d2"),
                read_only: SecretString::new("r2"),
            },
        ],
        SecretString::new("admin"),
    )
    .unwrap();
    api.mark(&healthy_id, "running", None).unwrap();
    api.mark(&stale_id, "running", None).unwrap();
    let socket = DaemonSocket::bind(&root).unwrap();
    let (stop, receiver) = watch::channel(false);
    let server = tokio::spawn(socket.serve(api.clone(), receiver));
    let daemon_api = api.clone();
    let daemon_registry = registry.clone();
    let stale_clone = stale.clone();
    let handler = tokio::spawn(async move {
        for _ in 0..2 {
            let command = commands.recv().await.unwrap();
            let result = match command.request {
                ControlRequest::Stop { instance_id } => {
                    daemon_api.mark(&instance_id, "stopped", None)
                }
                ControlRequest::Remove { instance_id } => {
                    daemon_registry.remove_record(&stale_clone)?;
                    daemon_api.remove(&instance_id)
                }
                _ => panic!("unexpected lifecycle request"),
            };
            command.reply.send(result.map(|()| None)).unwrap();
        }
        Ok::<(), PlatformError>(())
    });

    let expected_cmd = stale_unregister_command(ServiceScope::User, stale.config_path());
    for sel in [InstanceSelector::from(stale_id), "stale".parse().unwrap()] {
        let mut diag = Vec::new();
        let error = remove_registered_instance(&registry, ServiceScope::User, &sel, &mut diag)
            .await
            .unwrap_err();
        let diag = String::from_utf8(diag).unwrap();
        assert_eq!(error.code(), ErrorCode::InstanceRegistryInvalid);
        assert!(diag.contains(&stale.canonical_config_path));
        assert!(diag.contains(&stale.data_path));
        assert!(diag.contains(&expected_cmd));
    }

    let manager = crate::service_manager::FakeServiceManager::default();
    let mut output = Vec::new();
    remove_registered_instance_by_config(
        &registry,
        &manager,
        ServiceScope::User,
        &stale_config,
        temp.path(),
        &mut output,
    )
    .await
    .unwrap();
    handler.await.unwrap().unwrap();
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains(&format!("INSTANCE_REMOVED {stale_id}"))
    );
    assert!(stale_config.exists());
    assert!(healthy_config.exists() && healthy_data.join("control.sqlite").exists());
    assert_eq!(
        registry.list_scope(ServiceScope::User).unwrap(),
        vec![healthy]
    );
    let live = api.list().unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].instance_id, healthy_id.as_str());
    assert_eq!(live[0].state, "running");
    stop.send(true).unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_remove_by_config_and_healthy_positional_remove_coexist_with_stale_entry() {
    let temp = tempfile::Builder::new()
        .prefix("scoped-stale-off-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = temp.path().join("ocd");
    let registry = InstanceRegistry::with_roots(temp.path().join("system"), root.clone());
    let healthy_config = temp.path().join("healthy.toml");
    let healthy_data = temp.path().join("healthy-data");
    let stale_config = temp.path().join("stale.toml");
    let stale_data = temp.path().join("stale-data");
    let healthy_name = "healthy".parse().unwrap();
    let stale_name = "stale".parse().unwrap();
    crate::setup::create_instance(
        &root,
        ServiceScope::User,
        &healthy_config,
        &healthy_data,
        Some(&healthy_name),
    )
    .unwrap();
    crate::setup::create_instance(
        &root,
        ServiceScope::User,
        &stale_config,
        &stale_data,
        Some(&stale_name),
    )
    .unwrap();
    let healthy = registry
        .register(&healthy_config, ServiceScope::User, SystemTime::now())
        .unwrap();
    let stale = registry
        .register(&stale_config, ServiceScope::User, SystemTime::now())
        .unwrap();
    let healthy_id = healthy.instance_id().unwrap();
    std::fs::remove_file(stale_data.join("control.sqlite")).unwrap();

    // Online daemon without a verified runtime for stale_config must fail closed.
    let (api, mut commands) = DaemonApi::channel(
        std::slice::from_ref(&healthy),
        vec![RegisteredTokens {
            instance_id: healthy_id,
            deployer: SecretString::new("d1"),
            read_only: SecretString::new("r1"),
        }],
        SecretString::new("admin"),
    )
    .unwrap();
    let socket = DaemonSocket::bind(&root).unwrap();
    let (stop, receiver) = watch::channel(false);
    let server = tokio::spawn(socket.serve(api.clone(), receiver));
    let manager = crate::service_manager::FakeServiceManager::default();
    assert_eq!(
        remove_registered_instance_by_config(
            &registry,
            &manager,
            ServiceScope::User,
            &stale_config,
            temp.path(),
            &mut Vec::new(),
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::InstanceRegistryInvalid
    );
    // Positional remove of the healthy sibling still works while the stale entry exists.
    let daemon_api = api.clone();
    let daemon_registry = registry.clone();
    let healthy_clone = healthy.clone();
    let handler = tokio::spawn(async move {
        let command = commands.recv().await.unwrap();
        let result = match command.request {
            ControlRequest::Remove { instance_id } => {
                daemon_registry.remove_record(&healthy_clone)?;
                daemon_api.remove(&instance_id)
            }
            _ => panic!("unexpected lifecycle request"),
        };
        command.reply.send(result.map(|()| None)).unwrap();
        Ok::<(), PlatformError>(())
    });
    let mut out = Vec::new();
    remove_registered_instance(
        &registry,
        ServiceScope::User,
        &"healthy".parse().unwrap(),
        &mut out,
    )
    .await
    .unwrap();
    handler.await.unwrap().unwrap();
    assert!(
        String::from_utf8(out)
            .unwrap()
            .contains(&format!("INSTANCE_REMOVED {healthy_id}"))
    );
    stop.send(true).unwrap();
    server.await.unwrap().unwrap();

    // Offline remove refuses when the service manager reports active.
    manager.start(ServiceScope::User).unwrap();
    assert_eq!(
        remove_registered_instance_by_config(
            &registry,
            &manager,
            ServiceScope::User,
            &stale_config,
            temp.path(),
            &mut Vec::new(),
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::InstanceRegistryInvalid
    );
    manager.stop(ServiceScope::User).unwrap();

    // Offline remove succeeds under DaemonLock and preserves config and data.
    let mut out = Vec::new();
    remove_registered_instance_by_config(
        &registry,
        &manager,
        ServiceScope::User,
        &stale_config,
        temp.path(),
        &mut out,
    )
    .await
    .unwrap();
    assert!(
        String::from_utf8(out)
            .unwrap()
            .contains("INSTANCE_REMOVED_CONFIG")
    );
    assert!(stale_config.exists() && healthy_config.exists());
    assert!(healthy_data.join("control.sqlite").exists());
    assert!(registry.list_scope(ServiceScope::User).unwrap().is_empty());
    assert_eq!(
        remove_registered_instance_by_config(
            &registry,
            &manager,
            ServiceScope::User,
            &stale_config,
            temp.path(),
            &mut Vec::new(),
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::InstanceNotFound
    );
    assert!(stale.config_path().exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_by_config_stops_failed_active_runtime_and_retries_remove() {
    let temp = tempfile::Builder::new()
        .prefix("scoped-failed-rm-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = temp.path().join("ocd");
    let registry = InstanceRegistry::with_roots(temp.path().join("system"), root.clone());
    let stale_config = temp.path().join("stale.toml");
    let stale_data = temp.path().join("stale-data");
    crate::setup::create_instance(&root, ServiceScope::User, &stale_config, &stale_data, None)
        .unwrap();
    let stale = registry
        .register(&stale_config, ServiceScope::User, SystemTime::now())
        .unwrap();
    let stale_id = stale.instance_id().unwrap();
    std::fs::remove_file(stale_data.join("control.sqlite")).unwrap();

    let (api, mut commands) = DaemonApi::channel(
        std::slice::from_ref(&stale),
        vec![RegisteredTokens {
            instance_id: stale_id,
            deployer: SecretString::new("d1"),
            read_only: SecretString::new("r1"),
        }],
        SecretString::new("admin"),
    )
    .unwrap();
    api.mark(&stale_id, "failed", Some(ErrorCode::RuntimeUnavailable))
        .unwrap();
    let socket = DaemonSocket::bind(&root).unwrap();
    let (stop, receiver) = watch::channel(false);
    let server = tokio::spawn(socket.serve(api.clone(), receiver));
    let daemon_api = api.clone();
    let daemon_registry = registry.clone();
    let stale_clone = stale.clone();
    let handler = tokio::spawn(async move {
        let mut saw_stop = false;
        let mut remove_attempts = 0;
        loop {
            let command = commands.recv().await.unwrap();
            match command.request {
                ControlRequest::Stop { instance_id } => {
                    assert_eq!(instance_id, stale_id);
                    saw_stop = true;
                    command.reply.send(Ok(None)).unwrap();
                }
                ControlRequest::Remove { instance_id } => {
                    assert_eq!(instance_id, stale_id);
                    assert!(saw_stop);
                    remove_attempts += 1;
                    if remove_attempts == 1 {
                        command
                            .reply
                            .send(Err(PlatformError::new(
                                ErrorCode::InstanceRegistryInvalid,
                                "failed runtime is still stopping",
                            )))
                            .unwrap();
                        continue;
                    }
                    daemon_registry.remove_record(&stale_clone)?;
                    daemon_api.remove(&instance_id)?;
                    command.reply.send(Ok(None)).unwrap();
                    break;
                }
                _ => panic!("unexpected lifecycle request"),
            }
        }
        assert_eq!(remove_attempts, 2);
        Ok::<(), PlatformError>(())
    });

    let manager = crate::service_manager::FakeServiceManager::default();
    let mut output = Vec::new();
    remove_registered_instance_by_config(
        &registry,
        &manager,
        ServiceScope::User,
        &stale_config,
        temp.path(),
        &mut output,
    )
    .await
    .unwrap();
    handler.await.unwrap().unwrap();
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains(&format!("INSTANCE_REMOVED {stale_id}"))
    );
    assert!(registry.list_scope(ServiceScope::User).unwrap().is_empty());
    assert!(stale_config.exists());
    stop.send(true).unwrap();
    server.await.unwrap().unwrap();
}

#[test]
fn stale_unregister_command_quotes_paths_with_spaces_or_metacharacters() {
    let plain = Path::new("/var/lib/open-compute/instances/app/compute.toml");
    assert_eq!(
        stale_unregister_command(ServiceScope::User, plain),
        "ocd --config /var/lib/open-compute/instances/app/compute.toml instance remove"
    );
    let spaced = Path::new("/tmp/my app's dir/compute.toml");
    assert_eq!(
        stale_unregister_command(ServiceScope::System, spaced),
        "ocd --system --config '/tmp/my app'\\''s dir/compute.toml' instance remove"
    );
}

#[test]
fn resolve_exact_config_path_and_diagnosis_reject_invalid_paths() {
    let temp = tempfile::tempdir().unwrap();
    assert_eq!(
        resolve_exact_config_path(temp.path(), Path::new("/"))
            .unwrap_err()
            .code(),
        ErrorCode::ConfigPathInvalid
    );
    assert_eq!(
        resolve_exact_config_path(temp.path(), &temp.path().join("no-such-dir/compute.toml"))
            .unwrap_err()
            .code(),
        ErrorCode::ConfigPathInvalid
    );
    let mut out = Vec::new();
    let err = write_missing_data_diagnosis(
        ServiceScope::User,
        Path::new("/tmp/bad\nconfig/compute.toml"),
        Path::new("/tmp/data"),
        &mut out,
    );
    assert_eq!(err.code(), ErrorCode::PathInvalid);
    assert!(out.is_empty());

    // Non-directory root causes symlink_metadata(root/ocd.lock) to fail with ENOTDIR.
    let file_root = temp.path().join("not-a-dir");
    std::fs::write(&file_root, b"x").unwrap();
    assert_eq!(
        offline_if_unlocked::<()>(&file_root).unwrap_err().code(),
        ErrorCode::PathInvalid
    );
}

fn spawn_raw_daemon_responder(
    root: &Path,
    responses: Vec<&'static str>,
) -> std::thread::JoinHandle<()> {
    let run = root.join("run");
    std::fs::create_dir_all(&run).unwrap();
    std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700)).unwrap();
    let sock = run.join("control.sock");
    let _ = std::fs::remove_file(&sock);
    let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        for body in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            let _ = BufReader::new(stream.try_clone().unwrap()).read_line(&mut line);
            let _ = writeln!(stream, "{body}");
            let _ = stream.flush();
        }
    })
}

#[test]
fn send_and_read_daemon_map_error_codes_and_rejections() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let root = temp.path().join("ocd");
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let server = spawn_raw_daemon_responder(
        &root,
        vec![
            r#"{"ok":false,"error":"INSTANCE_NOT_FOUND"}"#,
            r#"{"ok":false,"error":"CONFIG_PATH_INVALID"}"#,
            r#"{"ok":false,"error":"CONFIG_INVALID"}"#,
            r#"{"ok":false,"error":"PATH_INVALID"}"#,
            r#"{"ok":false,"error":"MIGRATION_FAILED"}"#,
            r#"{"ok":false,"error":"SOMETHING_ELSE"}"#,
            r#"{"ok":false,"error":"RUNTIME_UNAVAILABLE"}"#,
            r#"{"ok":false,"error":"RUNTIME_UNAVAILABLE"}"#,
        ],
    );
    let expected = [
        ErrorCode::InstanceNotFound,
        ErrorCode::ConfigPathInvalid,
        ErrorCode::ConfigInvalid,
        ErrorCode::PathInvalid,
        ErrorCode::MigrationFailed,
        ErrorCode::RuntimeUnavailable,
    ];
    for code in expected {
        assert_eq!(send(&root, &ControlRequest::List).unwrap_err().code(), code);
    }
    assert_eq!(
        read_daemon(&root).err().unwrap().code(),
        ErrorCode::RuntimeUnavailable
    );
    assert_eq!(
        read_daemon_registrations(&root).err().unwrap().code(),
        ErrorCode::RuntimeUnavailable
    );
    server.join().unwrap();
}

#[tokio::test]
async fn remove_registered_instance_reports_invalid_ambiguous_and_duplicate_missing_entries() {
    // 1. Ambiguous healthy + missing-data entries sharing the same name.
    let temp = tempfile::Builder::new()
        .prefix("scoped-amb-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = temp.path().join("ocd");
    let registry = InstanceRegistry::with_roots(temp.path().join("system"), root.clone());
    let cfg_a = temp.path().join("a.toml");
    let data_a = temp.path().join("a-data");
    let cfg_b = temp.path().join("b.toml");
    let data_b = temp.path().join("b-data");
    let name_a = "shared".parse().unwrap();
    let name_b = "other".parse().unwrap();
    crate::setup::create_instance(&root, ServiceScope::User, &cfg_a, &data_a, Some(&name_a))
        .unwrap();
    crate::setup::create_instance(&root, ServiceScope::User, &cfg_b, &data_b, Some(&name_b))
        .unwrap();
    registry
        .register(&cfg_a, ServiceScope::User, SystemTime::now())
        .unwrap();
    registry
        .register(&cfg_b, ServiceScope::User, SystemTime::now())
        .unwrap();
    let b_text = std::fs::read_to_string(&cfg_b)
        .unwrap()
        .replace("name = \"other\"", "name = \"shared\"");
    std::fs::write(&cfg_b, b_text).unwrap();
    std::fs::remove_file(data_b.join("control.sqlite")).unwrap();

    assert_eq!(
        remove_registered_instance(
            &registry,
            ServiceScope::User,
            &"shared".parse().unwrap(),
            &mut Vec::new(),
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::InstanceRegistryInvalid
    );

    // 2. Two missing-data entries sharing the same name.
    std::fs::remove_file(data_a.join("control.sqlite")).unwrap();
    assert_eq!(
        remove_registered_instance(
            &registry,
            ServiceScope::User,
            &"shared".parse().unwrap(),
            &mut Vec::new(),
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::InstanceRegistryInvalid
    );

    // 3. Invalid (corrupt TOML) entry surfaces its error when no healthy/missing match exists.
    std::fs::write(&cfg_a, "not valid toml = [\n").unwrap();
    std::fs::write(&cfg_b, "not valid toml = [\n").unwrap();
    assert!(
        remove_registered_instance(
            &registry,
            ServiceScope::User,
            &"nonexistent".parse().unwrap(),
            &mut Vec::new(),
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn remove_by_config_rejects_control_chars_and_duplicate_daemon_registrations() {
    let temp = tempfile::Builder::new()
        .prefix("scoped-dup-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = temp.path().join("ocd");
    let registry = InstanceRegistry::with_roots(temp.path().join("system"), root.clone());
    let manager = crate::service_manager::FakeServiceManager::default();
    assert_eq!(
        remove_registered_instance_by_config(
            &registry,
            &manager,
            ServiceScope::User,
            &temp.path().join("bad\nname.toml"),
            temp.path(),
            &mut Vec::new(),
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::PathInvalid
    );

    let cfg = temp.path().join("app.toml");
    let data = temp.path().join("app-data");
    crate::setup::create_instance(&root, ServiceScope::User, &cfg, &data, None).unwrap();
    let record = registry
        .register(&cfg, ServiceScope::User, SystemTime::now())
        .unwrap();
    let id_a = open_compute_core::InstanceId::generate();
    let id_b = open_compute_core::InstanceId::generate();
    let dup_payload = serde_json::json!({
        "ok": true,
        "registrations": [
            {"instance_id": id_a.as_str(), "config_path": record.config_path(), "state": "running"},
            {"instance_id": id_b.as_str(), "config_path": record.config_path(), "state": "running"}
        ]
    })
    .to_string();
    let dup_static: &'static str = Box::leak(dup_payload.into_boxed_str());
    let server = spawn_raw_daemon_responder(&root, vec![dup_static]);
    assert_eq!(
        remove_registered_instance_by_config(
            &registry,
            &manager,
            ServiceScope::User,
            &cfg,
            temp.path(),
            &mut Vec::new(),
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::InstanceRegistryInvalid
    );
    server.join().unwrap();
}

#[tokio::test]
async fn stop_and_remove_runtime_propagates_non_registry_stop_error_for_failed_state() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let root = temp.path().join("ocd");
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let id = open_compute_core::InstanceId::generate();
    let server = spawn_raw_daemon_responder(
        &root,
        vec![
            r#"{"ok":false,"error":"INSTANCE_NOT_FOUND"}"#,
            r#"{"ok":false,"error":"INSTANCE_REGISTRY_INVALID"}"#,
            r#"{"ok":true}"#,
        ],
    );
    assert_eq!(
        stop_and_remove_runtime(&root, id, "failed")
            .await
            .unwrap_err()
            .code(),
        ErrorCode::InstanceNotFound
    );
    stop_and_remove_runtime(&root, id, "failed").await.unwrap();
    server.join().unwrap();
}
