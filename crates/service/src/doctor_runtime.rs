//! Read-only embedded identity checks and explicitly mutating full runtime diagnostics.

use super::{DoctorCheck, ServiceScope, bound_value, failed, ok, skipped};
use crate::config_load::LoadedConfig;
use open_compute_artifacts::{ObjectBackend, preflight_object_storage, preflight_r2};
use open_compute_core::{ErrorCode, ObjectStorageKind, PlatformError, Redactor, SystemClock};
use open_compute_core::{InstanceId, StartupId};
use open_compute_runtime::{
    DirectoryServicePath, ExternalServiceAddress, OsJitter, PlatformReleaseMeta,
    StaticConfigCompiler, SupervisorState, WorkerdSupervisor, WorkerdSupervisorOptions,
    embedded_runtime_lock, inspect_embedded_runtime, materialize_embedded_runtime,
};
use open_compute_storage::data_dir::inspect_durable_object_storage;
use open_compute_storage::inspect::DataRootInspect;
use std::sync::Arc;
use std::time::Duration;

pub(super) fn inspect(checks: &mut Vec<DoctorCheck>, loaded: &LoadedConfig) -> Option<String> {
    let result = (|| -> Result<String, PlatformError> {
        let (lock, _) = embedded_runtime_lock()?;
        let present = inspect_embedded_runtime(&loaded.config.data.path.join("runtime"))?;
        checks.push(ok(
            "runtime_binary",
            if present {
                "embedded runtime package is materialized"
            } else {
                "embedded runtime is available; materialization has not run"
            },
            Some(bound_value(&lock.expected_version_output, 32)),
        ));
        Ok(lock.expected_version_output)
    })();
    match result {
        Ok(version) => Some(version),
        Err(error) => {
            checks.push(failed(
                "runtime_binary",
                error.code(),
                error.message(),
                None,
            ));
            None
        }
    }
}

pub(super) async fn run_full_extras(
    checks: &mut Vec<DoctorCheck>,
    loaded: &LoadedConfig,
    scope: ServiceScope,
    root: &DataRootInspect,
    backend: Option<&ObjectBackend>,
    instance_id: Option<InstanceId>,
) {
    // The inspection owns an exclusive flock, retained through the complete child lifecycle.
    if !root.holds_inspect_lock() {
        checks.push(failed(
            "runtime_cycle",
            ErrorCode::DataDirInUse,
            "exclusive data directory ownership is required",
            None,
        ));
        return;
    }
    match (backend, instance_id) {
        (Some(backend), Some(instance_id)) => {
            match preflight_object_storage(backend, instance_id, StartupId::generate()).await {
                Ok(_) => {
                    checks.push(ok(
                        "object_storage_canary",
                        "object storage preflight canary succeeded",
                        None,
                    ));
                    if backend.kind() == ObjectStorageKind::Local {
                        checks.push(ok(
                            "local_fsync",
                            "local object publication and directory fsync succeeded",
                            None,
                        ));
                    }
                }
                Err(err) => {
                    checks.push(failed(
                        "object_storage_canary",
                        err.code(),
                        err.message(),
                        None,
                    ));
                    if backend.kind() == ObjectStorageKind::Local {
                        checks.push(failed("local_fsync", err.code(), err.message(), None));
                    }
                }
            }
            match preflight_r2(backend, instance_id, StartupId::generate()).await {
                Ok(outcome) => {
                    let value = if outcome.multi_delete {
                        "multi_delete".to_owned()
                    } else {
                        "single_delete_fallback".to_owned()
                    };
                    checks.push(ok(
                        "r2_canary",
                        "R2 provider capability preflight succeeded",
                        Some(value.clone()),
                    ));
                    if backend.kind() == ObjectStorageKind::S3 {
                        checks.push(ok(
                            "s3_provider_capability",
                            "S3 provider supports the required object operations",
                            Some(value),
                        ));
                    }
                }
                Err(err) => {
                    checks.push(failed("r2_canary", err.code(), err.message(), None));
                    if backend.kind() == ObjectStorageKind::S3 {
                        checks.push(failed(
                            "s3_provider_capability",
                            err.code(),
                            err.message(),
                            None,
                        ));
                    }
                }
            }
        }
        _ => checks.push(skipped(
            "object_storage_canary",
            "object storage canary requires connectivity and stored identity",
        )),
    }
    if backend.is_none() || instance_id.is_none() {
        checks.push(skipped(
            "r2_canary",
            "R2 canary requires connectivity and stored identity",
        ));
        checks.push(skipped(
            match loaded.config.object_storage.kind() {
                ObjectStorageKind::Local => "local_fsync",
                ObjectStorageKind::S3 => "s3_provider_capability",
            },
            "backend capability check requires connectivity and stored identity",
        ));
    }

    let runtime_dir = root.root.join("runtime");
    let package =
        match tokio::task::spawn_blocking(move || materialize_embedded_runtime(&runtime_dir)).await
        {
            Ok(Ok(package)) => package,
            Ok(Err(error)) => {
                checks.push(failed("runtime_cycle", error.code(), error.message(), None));
                return;
            }
            Err(_) => {
                checks.push(failed(
                    "runtime_cycle",
                    ErrorCode::RuntimeInvalid,
                    "embedded runtime task failed",
                    None,
                ));
                return;
            }
        };
    let lease_path = root.root.join("runtime/child.lease");
    let runtime = match package
        .verify(
            Duration::from_millis(loaded.config.runtime.startup_timeout_ms),
            &Redactor::new(),
            &lease_path,
        )
        .await
    {
        Ok(runtime) => runtime,
        Err(error) => {
            checks.push(failed("runtime_cycle", error.code(), error.message(), None));
            return;
        }
    };
    let Some(instance_id) = instance_id else {
        checks.push(skipped(
            "runtime_cycle",
            "temporary runtime requires stored platform identity",
        ));
        return;
    };
    let sockets = match crate::instance_control::runtime_dir_for(scope, &instance_id, None) {
        Ok(path) => path,
        Err(error) => {
            checks.push(failed("runtime_cycle", error.code(), error.message(), None));
            return;
        }
    };
    let compiler = StaticConfigCompiler::new(
        runtime.clone(),
        package.lock_path(),
        package.assets_dir(),
        root.root.join("runtime"),
        sockets.join("doctor.sock"),
        PlatformReleaseMeta {
            version: env!("CARGO_PKG_VERSION").to_owned(),
        },
        Duration::from_millis(loaded.config.runtime.startup_timeout_ms),
        Redactor::new(),
    )
    .with_durable_objects_config(loaded.config.durable_objects.clone());
    let do_storage = match inspect_durable_object_storage(
        &loaded.config.data.path,
        &instance_id.to_string(),
        runtime.version_output(),
    ) {
        Ok(path) => path,
        Err(error) => {
            checks.push(failed("runtime_cycle", error.code(), error.message(), None));
            return;
        }
    };
    let directory = match DirectoryServicePath::local("do-storage", &do_storage) {
        Ok(directory) => directory,
        Err(error) => {
            checks.push(failed("runtime_cycle", error.code(), error.message(), None));
            return;
        }
    };
    let doctor_cache_dir = root.root.join("cache-workerd");
    let doctor_kv_do_dir = root.root.join("kv-workerd-do");
    let doctor_kv_blobs_dir = root.root.join("kv-workerd-blobs");
    let doctor_d1_do_dir = root.root.join("d1-workerd-do");
    let doctor_assets_dir = root.root.join("assets-workerd");
    let extra_directories = match (|| -> Result<Vec<DirectoryServicePath>, PlatformError> {
        open_compute_storage::fs::ensure_dir_secure(&doctor_cache_dir)?;
        open_compute_storage::fs::ensure_dir_secure(&doctor_kv_do_dir)?;
        open_compute_storage::fs::ensure_dir_secure(&doctor_kv_blobs_dir)?;
        open_compute_storage::fs::ensure_dir_secure(&doctor_d1_do_dir)?;
        open_compute_storage::fs::ensure_dir_secure(&doctor_assets_dir)?;
        Ok(vec![
            directory,
            DirectoryServicePath::cache_dir(&doctor_cache_dir)?,
            DirectoryServicePath::kv_do_storage(&doctor_kv_do_dir)?,
            DirectoryServicePath::kv_blobs(&doctor_kv_blobs_dir)?,
            DirectoryServicePath::d1_do_storage(&doctor_d1_do_dir)?,
            DirectoryServicePath::assets_disk(&doctor_assets_dir)?,
        ])
    })() {
        Ok(directories) => directories,
        Err(error) => {
            checks.push(failed("runtime_cycle", error.code(), error.message(), None));
            return;
        }
    };
    #[cfg(unix)]
    let (supervisor, _listeners_guard) = {
        let runtime_source_addr = sockets.join("doctor-source.sock");
        let binding_backend_addr = sockets.join("doctor-bindings.sock");
        let observability_backend_addr = sockets.join("doctor-observability.sock");
        let listeners = (|| {
            let source = crate::http::PrivateUnixListener::bind(runtime_source_addr.clone())?;
            let binding = crate::http::PrivateUnixListener::bind(binding_backend_addr.clone())?;
            let observability =
                crate::http::PrivateUnixListener::bind(observability_backend_addr.clone())?;
            let external = vec![
                ExternalServiceAddress::unix("runtime-source", &runtime_source_addr)?,
                ExternalServiceAddress::unix("binding-backend", &binding_backend_addr)?,
                ExternalServiceAddress::unix("observability-backend", &observability_backend_addr)?,
            ];
            Ok::<_, PlatformError>((source, binding, observability, external))
        })();
        let (runtime_source, binding_backend, observability_backend, external) = match listeners {
            Ok(listeners) => listeners,
            Err(error) => {
                checks.push(failed("runtime_cycle", error.code(), error.message(), None));
                return;
            }
        };
        let supervisor = WorkerdSupervisor::new(
            WorkerdSupervisorOptions {
                runtime,
                compiler,
                config: loaded.config.runtime.clone(),
                clock: Arc::new(SystemClock),
                jitter: Arc::new(OsJitter),
                lease_path: Some(lease_path),
            },
            external,
            extra_directories,
        );
        (
            supervisor,
            (runtime_source, binding_backend, observability_backend),
        )
    };
    #[cfg(windows)]
    let (supervisor, _listeners_guard) = {
        let setup = (|| {
            let mtls = Arc::new(open_compute_runtime::mtls::GenerationMtls::generate()?);
            let source = crate::http::LoopbackMtlsListener::bind(
                mtls.callback_server_config_runtime_source(),
            )?;
            let binding = crate::http::LoopbackMtlsListener::bind(
                mtls.callback_server_config_binding_backend(),
            )?;
            let observability = crate::http::LoopbackMtlsListener::bind(
                mtls.callback_server_config_observability_backend(),
            )?;
            let external = vec![
                ExternalServiceAddress::loopback_https(
                    "runtime-source",
                    source.local_addr(),
                    open_compute_runtime::mtls::RUNTIME_SOURCE_DNS_SAN,
                )?,
                ExternalServiceAddress::loopback_https(
                    "binding-backend",
                    binding.local_addr(),
                    open_compute_runtime::mtls::BINDING_BACKEND_DNS_SAN,
                )?,
                ExternalServiceAddress::loopback_https(
                    "observability-backend",
                    observability.local_addr(),
                    open_compute_runtime::mtls::OBSERVABILITY_BACKEND_DNS_SAN,
                )?,
            ];
            Ok::<_, PlatformError>((mtls, source, binding, observability, external))
        })();
        let (mtls, runtime_source, binding_backend, observability_backend, external) = match setup {
            Ok(values) => values,
            Err(error) => {
                checks.push(failed("runtime_cycle", error.code(), error.message(), None));
                return;
            }
        };
        let supervisor = WorkerdSupervisor::new_with_mtls(
            WorkerdSupervisorOptions {
                runtime,
                compiler,
                config: loaded.config.runtime.clone(),
                clock: Arc::new(SystemClock),
                jitter: Arc::new(OsJitter),
                lease_path: Some(lease_path),
            },
            external,
            extra_directories,
            Some(open_compute_runtime::HostExtensionBrokerRegistry::new()),
            mtls,
        );
        (
            supervisor,
            (runtime_source, binding_backend, observability_backend),
        )
    };
    supervisor.start();
    let deadline = tokio::time::Instant::now()
        + Duration::from_millis(loaded.config.runtime.startup_timeout_ms);
    let mut rx = supervisor.subscribe();
    let mut ready = false;
    loop {
        if rx.borrow().state == SupervisorState::Running {
            ready = true;
            break;
        }
        if tokio::time::Instant::now() > deadline {
            break;
        }
        tokio::select! {
            changed = rx.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
    supervisor.begin_drain();
    supervisor.shutdown().await;
    drop(_listeners_guard);
    if ready {
        checks.push(ok(
            "runtime_cycle",
            "temporary workerd compile start probe stop succeeded",
            None,
        ));
    } else {
        checks.push(failed(
            "runtime_cycle",
            ErrorCode::RuntimeExitedBeforeReady,
            "temporary workerd did not become ready",
            None,
        ));
    }
}
