//! Thin `ocd` binary: parse, log, exit-code adapter.

use open_compute_service::cli::{execute, parse_from};
use std::ffi::OsStr;
use std::io::{self, IsTerminal};
use std::process::ExitCode;

fn main() -> ExitCode {
    #[cfg(windows)]
    if is_windows_service_invocation() {
        return windows_service_entry::run();
    }
    if let Some((max_address_space_bytes, max_cpu_seconds)) = document_parser_child_limits() {
        if apply_document_parser_limits(max_address_space_bytes, max_cpu_seconds).is_err() {
            return ExitCode::from(70);
        }
        let stdin = io::stdin();
        let stdout = io::stdout();
        return match open_compute_document_parser::run_child(stdin.lock(), stdout.lock()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::from(70),
        };
    }
    let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    else {
        return ExitCode::from(open_compute_service::exit::ExitClass::Run.code());
    };
    runtime.block_on(run_cli())
}

async fn run_cli() -> ExitCode {
    let cli = match parse_from(std::env::args_os()) {
        Ok(cli) => cli,
        Err(err) => {
            let _ = err.print();
            if err.kind() == clap::error::ErrorKind::DisplayHelp
                || err.kind() == clap::error::ErrorKind::DisplayVersion
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::from(open_compute_service::exit::ExitClass::Cli.code());
        }
    };
    #[cfg(windows)]
    let log_scope = match &cli.command {
        open_compute_service::cli::Command::Run
            if cli.config.is_none() && cli.instance.is_none() =>
        {
            Some(if cli.system {
                open_compute_service::instance_registry::ServiceScope::System
            } else {
                open_compute_service::instance_registry::ServiceScope::User
            })
        }
        _ => None,
    };
    #[cfg(windows)]
    init_tracing(log_scope);
    #[cfg(not(windows))]
    init_tracing();
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    execute(cli, &mut stdout, &mut stderr).await
}

fn document_parser_child_limits() -> Option<(u64, u64)> {
    let mut arguments = std::env::args_os();
    let _program = arguments.next();
    if arguments.next().as_deref() != Some(OsStr::new("__document-parser-v1")) {
        return None;
    }
    let max_address_space_bytes = arguments.next()?.to_str()?.parse().ok()?;
    let max_cpu_seconds = arguments.next()?.to_str()?.parse().ok()?;
    if arguments.next().is_some() || max_address_space_bytes == 0 || max_cpu_seconds == 0 {
        return None;
    }
    Some((max_address_space_bytes, max_cpu_seconds))
}

#[cfg(unix)]
fn apply_document_parser_limits(
    max_address_space_bytes: u64,
    max_cpu_seconds: u64,
) -> io::Result<()> {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    fn lower(resource: Resource, requested: u64) -> io::Result<()> {
        let inherited = getrlimit(resource);
        let bounded = inherited
            .maximum
            .map_or(requested, |limit| limit.min(requested));
        setrlimit(
            resource,
            Rlimit {
                current: Some(bounded),
                maximum: Some(bounded),
            },
        )
        .map_err(io::Error::other)
    }

    #[cfg(target_os = "macos")]
    {
        // Darwin exposes RLIMIT_AS but rejects setrlimit requests. Keep the
        // other independent child fences active; macOS RSS enforcement remains
        // an explicit release-qualification item.
        let _ = lower(Resource::As, max_address_space_bytes);
    }
    #[cfg(not(target_os = "macos"))]
    lower(Resource::As, max_address_space_bytes)?;
    lower(Resource::Cpu, max_cpu_seconds)?;
    lower(Resource::Core, 0)?;
    lower(Resource::Fsize, 0)
}

#[cfg(windows)]
fn apply_document_parser_limits(
    _max_address_space_bytes: u64,
    _max_cpu_seconds: u64,
) -> io::Result<()> {
    // On Windows the parent enforces Job Object memory, CPU, and process limits
    // through `open_compute_host::ChildTree`.
    Ok(())
}

#[cfg(windows)]
fn is_windows_service_invocation() -> bool {
    let mut arguments = std::env::args_os();
    let _program = arguments.next();
    arguments.next().as_deref() == Some(OsStr::new("__windows-service-v1"))
}

#[cfg(windows)]
mod windows_service_entry {
    use open_compute_service::exit::ExitClass;
    use open_compute_service::instance_registry::{InstanceRegistry, ServiceScope};
    use std::ffi::OsString;
    use std::io::Write as _;
    use std::process::ExitCode;
    use std::time::Duration;
    use tokio::sync::watch;
    use windows_service::define_windows_service;
    use windows_service::service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    use windows_service::service_dispatcher;

    const SERVICE_NAME: &str = "OpenCompute";

    define_windows_service!(ffi_service_main, service_main);

    pub(super) fn run() -> ExitCode {
        // Connect to the Windows SCM on the main thread before spawning any
        // general Tokio runtime or update checks. Direct terminal invocation
        // fails here and must never fall back to foreground `run`.
        if let Err(err) = service_dispatcher::start(SERVICE_NAME, ffi_service_main) {
            let _ = writeln!(
                std::io::stderr(),
                "__windows-service-v1 must be started by the Windows Service Control Manager: {err}"
            );
            return ExitCode::from(ExitClass::Cli.code());
        }
        ExitCode::SUCCESS
    }

    fn service_main(_arguments: Vec<OsString>) {
        if let Err(err) = run_service() {
            let _ = writeln!(std::io::stderr(), "OpenCompute service failed: {err}");
        }
    }

    fn run_service() -> windows_service::Result<()> {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, OnceLock};

        super::init_tracing(Some(ServiceScope::System));
        tracing::info!(scope = "system", "Windows service starting");
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let status_handle_slot =
            Arc::new(OnceLock::<service_control_handler::ServiceStatusHandle>::new());
        let stop_pending_sent = Arc::new(AtomicBool::new(false));
        let event_handle_slot = Arc::clone(&status_handle_slot);
        let event_stop_pending = Arc::clone(&stop_pending_sent);
        let event_handler = move |control_event| -> ServiceControlHandlerResult {
            match control_event {
                ServiceControl::Stop | ServiceControl::Preshutdown | ServiceControl::Shutdown => {
                    if let Some(handle) = event_handle_slot.get()
                        && !event_stop_pending.swap(true, Ordering::AcqRel)
                    {
                        let _ = handle.set_service_status(ServiceStatus {
                            service_type: ServiceType::OWN_PROCESS,
                            current_state: ServiceState::StopPending,
                            controls_accepted: ServiceControlAccept::empty(),
                            exit_code: ServiceExitCode::Win32(0),
                            checkpoint: 1,
                            wait_hint: Duration::from_secs(30),
                            process_id: None,
                        });
                        tracing::info!(scope = "system", "Windows service stopping");
                    }
                    let _ = shutdown_tx.send(true);
                    ServiceControlHandlerResult::NoError
                }
                ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                _ => ServiceControlHandlerResult::NotImplemented,
            }
        };
        let status_handle = service_control_handler::register(SERVICE_NAME, event_handler)?;
        let _ = status_handle_slot.set(status_handle);
        let _ = status_handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::StartPending,
            controls_accepted: ServiceControlAccept::empty(),
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 1,
            wait_hint: Duration::from_secs(30),
            process_id: None,
        });

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build();
        let registry = InstanceRegistry::production();
        let (code, run_result) = match (runtime, registry) {
            (Ok(runtime), Ok(registry)) => {
                let _ = status_handle.set_service_status(ServiceStatus {
                    service_type: ServiceType::OWN_PROCESS,
                    current_state: ServiceState::Running,
                    controls_accepted: ServiceControlAccept::STOP
                        | ServiceControlAccept::PRESHUTDOWN
                        | ServiceControlAccept::SHUTDOWN,
                    exit_code: ServiceExitCode::Win32(0),
                    checkpoint: 0,
                    wait_hint: Duration::default(),
                    process_id: None,
                });
                let result =
                    runtime.block_on(open_compute_service::run::run_platform_with_shutdown(
                        ServiceScope::System,
                        registry,
                        shutdown_rx,
                    ));
                if !stop_pending_sent.swap(true, Ordering::AcqRel) {
                    let _ = status_handle.set_service_status(ServiceStatus {
                        service_type: ServiceType::OWN_PROCESS,
                        current_state: ServiceState::StopPending,
                        controls_accepted: ServiceControlAccept::empty(),
                        exit_code: ServiceExitCode::Win32(0),
                        checkpoint: 1,
                        wait_hint: Duration::from_secs(30),
                        process_id: None,
                    });
                    tracing::info!(scope = "system", "Windows service stopping");
                }
                let code = if result.is_ok() { 0 } else { 1 };
                (code, result)
            }
            (_, Err(err)) => (1, Err(err)),
            (Err(_), _) => (
                1,
                Err(open_compute_core::PlatformError::new(
                    open_compute_core::ErrorCode::RuntimeUnavailable,
                    "failed to initialize Tokio runtime for Windows service",
                )),
            ),
        };
        if let Err(err) = run_result {
            tracing::error!(
                code = err.code().as_str(),
                "Windows service exited with error"
            );
        }
        tracing::info!(
            scope = "system",
            exit_code = code,
            "Windows service stopped"
        );
        status_handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Stopped,
            controls_accepted: ServiceControlAccept::empty(),
            exit_code: ServiceExitCode::Win32(code),
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        })
    }
}

#[cfg(not(windows))]
fn init_tracing() {
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(io::stderr)
        .with_ansi(io::stderr().is_terminal())
        .with_current_span(false)
        .with_span_list(false)
        .finish();
    let _ = tracing::subscriber::set_global_default(subscriber);
}

#[cfg(windows)]
fn init_tracing(log_scope: Option<open_compute_service::instance_registry::ServiceScope>) {
    if let Some(scope) = log_scope
        && let Some(file) = open_windows_daemon_log(scope)
    {
        let writer = DaemonLogMakeWriter(std::sync::Arc::new(std::sync::Mutex::new(file)));
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(writer)
            .with_ansi(false)
            .with_current_span(false)
            .with_span_list(false)
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
        return;
    }
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(io::stderr)
        .with_ansi(io::stderr().is_terminal())
        .with_current_span(false)
        .with_span_list(false)
        .finish();
    let _ = tracing::subscriber::set_global_default(subscriber);
}

#[cfg(windows)]
fn open_windows_daemon_log(
    scope: open_compute_service::instance_registry::ServiceScope,
) -> Option<std::fs::File> {
    use std::io::{Seek as _, SeekFrom};

    let root = open_compute_service::instance_registry::InstanceRegistry::production()
        .ok()?
        .root_for(scope)
        .to_path_buf();
    if !root.is_dir() {
        return None;
    }
    let log_path = root.join("ocd.log");
    let mut file = open_compute_host::open_regular_nofollow(&log_path, true, true, false).ok()?;
    let _ = open_compute_host::set_private_file_permissions(&log_path);
    let _ = file.seek(SeekFrom::End(0));
    Some(file)
}

#[cfg(windows)]
struct DaemonLogMakeWriter(std::sync::Arc<std::sync::Mutex<std::fs::File>>);

#[cfg(windows)]
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for DaemonLogMakeWriter {
    type Writer = DaemonLogTeeWriter;

    fn make_writer(&'a self) -> Self::Writer {
        DaemonLogTeeWriter {
            file: std::sync::Arc::clone(&self.0),
            stderr: io::stderr(),
        }
    }
}

#[cfg(windows)]
struct DaemonLogTeeWriter {
    file: std::sync::Arc<std::sync::Mutex<std::fs::File>>,
    stderr: io::Stderr,
}

#[cfg(windows)]
impl io::Write for DaemonLogTeeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        use std::io::{Seek as _, SeekFrom};

        let stderr_result = self.stderr.write(buf);
        let file_result = {
            let mut file = self
                .file
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            file.seek(SeekFrom::End(0))
                .and_then(|_| file.write_all(buf))
        };
        match (file_result, stderr_result) {
            (Ok(()), _) => Ok(buf.len()),
            (Err(err), _) => Err(err),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let stderr_result = self.stderr.flush();
        let file_result = self
            .file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flush();
        file_result.and(stderr_result.or(Ok(())))
    }
}
