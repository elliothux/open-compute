//! Windows Service Control Manager (system scope) and Task Scheduler (user scope) adapters.

use super::{LOG_LINES, MAX_LOG_TAIL_BYTES, ServiceManager, last_log_lines, xml_escape};
use crate::instance_registry::{InstanceRegistry, ServiceScope};
use open_compute_core::{ErrorCode, PlatformError};
use open_compute_host::{file_identity, open_regular_nofollow};
use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows_service::service::{
    ServiceAccess, ServiceAction, ServiceActionType, ServiceErrorControl, ServiceFailureActions,
    ServiceFailureResetPeriod, ServiceInfo, ServiceSidType, ServiceStartType, ServiceState,
    ServiceType,
};
use windows_service::service_manager::{ServiceManager as ScmManager, ServiceManagerAccess};

pub(super) const SYSTEM_SERVICE_NAME: &str = "OpenCompute";
pub(super) const SYSTEM_SERVICE_DISPLAY_NAME: &str = "Open Compute";
pub(super) const SYSTEM_SERVICE_ACCOUNT: &str = r"NT SERVICE\OpenCompute";
const SERVICE_DISPATCH_ARG: &str = "__windows-service-v1";

/// Windows host service manager supporting both SCM (system) and Task Scheduler (user).
#[derive(Debug, Default)]
pub(super) struct WindowsServiceManager;

impl ServiceManager for WindowsServiceManager {
    fn install(
        &self,
        scope: ServiceScope,
        _service_user: Option<&str>,
        ocd_path: &Path,
    ) -> Result<(), PlatformError> {
        if !ocd_path.is_absolute() {
            return Err(service_err("service executable path must be absolute"));
        }
        match scope {
            ServiceScope::System => install_system_service(ocd_path),
            ServiceScope::User => install_user_task(ocd_path),
        }
    }

    fn enable(&self, scope: ServiceScope) -> Result<(), PlatformError> {
        match scope {
            ServiceScope::System => {
                let scm = open_scm(ServiceManagerAccess::CONNECT)?;
                let service = scm
                    .open_service(
                        SYSTEM_SERVICE_NAME,
                        ServiceAccess::CHANGE_CONFIG | ServiceAccess::QUERY_CONFIG,
                    )
                    .map_err(|_| service_err("failed to open OpenCompute Windows service"))?;
                let mut config = service
                    .query_config()
                    .map_err(|_| service_err("failed to query OpenCompute Windows service"))?;
                let executable_path =
                    extract_service_executable_path(config.executable_path.as_os_str())?;
                config.start_type = ServiceStartType::AutoStart;
                let info = ServiceInfo {
                    name: OsString::from(SYSTEM_SERVICE_NAME),
                    display_name: OsString::from(SYSTEM_SERVICE_DISPLAY_NAME),
                    service_type: config.service_type,
                    start_type: ServiceStartType::AutoStart,
                    error_control: config.error_control,
                    executable_path,
                    launch_arguments: vec![OsString::from(SERVICE_DISPATCH_ARG)],
                    dependencies: config.dependencies,
                    account_name: Some(OsString::from(SYSTEM_SERVICE_ACCOUNT)),
                    account_password: None,
                };
                service
                    .change_config(&info)
                    .map_err(|_| service_err("failed to enable OpenCompute Windows service"))
            }
            ServiceScope::User => {
                let task = user_task_name()?;
                schtasks(&["/Change", "/TN", &task, "/ENABLE"])
            }
        }
    }

    fn start(&self, scope: ServiceScope) -> Result<(), PlatformError> {
        match scope {
            ServiceScope::System => {
                let scm = open_scm(ServiceManagerAccess::CONNECT)?;
                let service = scm
                    .open_service(
                        SYSTEM_SERVICE_NAME,
                        ServiceAccess::START | ServiceAccess::QUERY_STATUS,
                    )
                    .map_err(|_| service_err("failed to open OpenCompute Windows service"))?;
                let status = service
                    .query_status()
                    .map_err(|_| service_err("failed to query OpenCompute service status"))?;
                if matches!(
                    status.current_state,
                    ServiceState::Running | ServiceState::StartPending
                ) {
                    return Ok(());
                }
                service
                    .start(&[] as &[OsString])
                    .map_err(|_| service_err("failed to start OpenCompute Windows service"))
            }
            ServiceScope::User => {
                let task = user_task_name()?;
                schtasks(&["/Run", "/TN", &task])
            }
        }
    }

    fn stop(&self, scope: ServiceScope) -> Result<(), PlatformError> {
        match scope {
            ServiceScope::System => {
                let scm = open_scm(ServiceManagerAccess::CONNECT)?;
                let service = scm
                    .open_service(
                        SYSTEM_SERVICE_NAME,
                        ServiceAccess::STOP | ServiceAccess::QUERY_STATUS,
                    )
                    .map_err(|_| service_err("failed to open OpenCompute Windows service"))?;
                let status = service
                    .query_status()
                    .map_err(|_| service_err("failed to query OpenCompute service status"))?;
                if status.current_state == ServiceState::Stopped {
                    return Ok(());
                }
                let _ = service
                    .stop()
                    .map_err(|_| service_err("failed to stop OpenCompute Windows service"))?;
                wait_scm_state(&service, ServiceState::Stopped, Duration::from_secs(30))
            }
            ServiceScope::User => {
                let root = InstanceRegistry::production()?
                    .root_for(ServiceScope::User)
                    .to_path_buf();
                let task = user_task_name()?;
                if crate::run::daemon_control::request_shutdown_daemon(&root).is_ok() {
                    let deadline = Instant::now() + Duration::from_secs(30);
                    while Instant::now() < deadline {
                        if !user_daemon_running(&root) && !user_task_is_running(&task)? {
                            return Ok(());
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
                if !user_daemon_running(&root) && !user_task_is_running(&task)? {
                    return Ok(());
                }
                schtasks(&["/End", "/TN", &task])?;
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline {
                    if !user_task_is_running(&task)? {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(service_err(
                    "OpenCompute scheduled task did not stop before deadline",
                ))
            }
        }
    }

    fn restart(&self, scope: ServiceScope) -> Result<(), PlatformError> {
        self.stop(scope)?;
        self.start(scope)
    }

    fn uninstall(&self, scope: ServiceScope) -> Result<(), PlatformError> {
        match scope {
            ServiceScope::System => {
                let scm = open_scm(ServiceManagerAccess::CONNECT)?;
                let Ok(service) = scm.open_service(
                    SYSTEM_SERVICE_NAME,
                    ServiceAccess::STOP | ServiceAccess::QUERY_STATUS | ServiceAccess::DELETE,
                ) else {
                    return Ok(());
                };
                if let Ok(status) = service.query_status()
                    && status.current_state != ServiceState::Stopped
                {
                    let _ = service.stop();
                    let _ =
                        wait_scm_state(&service, ServiceState::Stopped, Duration::from_secs(30));
                }
                service
                    .delete()
                    .map_err(|_| service_err("failed to delete OpenCompute Windows service"))
            }
            ServiceScope::User => {
                let _ = self.stop(ServiceScope::User);
                let task = user_task_name()?;
                if query_user_task_state(&task)?.is_none() {
                    return Ok(());
                }
                schtasks(&["/Delete", "/TN", &task, "/F"])
            }
        }
    }

    fn is_active(&self, scope: ServiceScope) -> Result<bool, PlatformError> {
        match scope {
            ServiceScope::System => {
                let scm = open_scm(ServiceManagerAccess::CONNECT)?;
                let Ok(service) =
                    scm.open_service(SYSTEM_SERVICE_NAME, ServiceAccess::QUERY_STATUS)
                else {
                    return Ok(false);
                };
                let status = service
                    .query_status()
                    .map_err(|_| service_err("failed to query OpenCompute service status"))?;
                Ok(matches!(
                    status.current_state,
                    ServiceState::Running | ServiceState::StartPending
                ))
            }
            ServiceScope::User => {
                let root = InstanceRegistry::production()?
                    .root_for(ServiceScope::User)
                    .to_path_buf();
                if user_daemon_running(&root) {
                    return Ok(true);
                }
                let task = user_task_name()?;
                user_task_is_running(&task)
            }
        }
    }

    fn logs(&self, scope: ServiceScope, _follow: bool) -> Result<String, PlatformError> {
        let log_path = daemon_log_path(scope)?;
        last_log_lines(&log_path)
    }

    fn stream_logs(
        &self,
        scope: ServiceScope,
        follow: bool,
        out: &mut dyn Write,
    ) -> Result<(), PlatformError> {
        let log_path = daemon_log_path(scope)?;
        if !follow {
            let output = last_log_lines(&log_path)?;
            return out.write_all(output.as_bytes()).map_err(|_| {
                PlatformError::new(ErrorCode::ConfigInvalid, "failed to write command output")
            });
        }
        let stop = Arc::new(AtomicBool::new(false));
        let ctrl_c_task = tokio::runtime::Handle::try_current().ok().map(|handle| {
            let stop_flag = Arc::clone(&stop);
            handle.spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    stop_flag.store(true, Ordering::Relaxed);
                }
            })
        });
        let result = follow_log_file(&log_path, out, &stop, LOG_FOLLOW_POLL_INTERVAL);
        if let Some(task) = ctrl_c_task {
            task.abort();
        }
        result
    }
}

const LOG_FOLLOW_BUFFER_LEN: usize = 16 * 1024;
const LOG_FOLLOW_POLL_INTERVAL: Duration = Duration::from_millis(100);

fn daemon_log_path(scope: ServiceScope) -> Result<PathBuf, PlatformError> {
    Ok(InstanceRegistry::production()?
        .root_for(scope)
        .join(crate::operator_log::OPERATOR_LOG_FILE_NAME))
}

struct FollowedLog {
    file: File,
    identity: (u64, u64),
    offset: u64,
}

fn log_read_err() -> PlatformError {
    PlatformError::new(
        ErrorCode::PlatformUnavailable,
        "failed to read the daemon log",
    )
}

fn log_write_err() -> PlatformError {
    PlatformError::new(ErrorCode::ConfigInvalid, "failed to write command output")
}

fn open_log_if_present(path: &Path) -> Result<Option<File>, PlatformError> {
    match open_regular_nofollow(path, false, false, false) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err(log_read_err()),
    }
}

fn read_retry(file: &mut File, buf: &mut [u8]) -> Result<usize, PlatformError> {
    loop {
        match file.read(buf) {
            Ok(n) => return Ok(n),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => return Err(log_read_err()),
        }
    }
}

fn write_and_flush(out: &mut dyn Write, bytes: &[u8]) -> Result<bool, PlatformError> {
    match out.write_all(bytes).and_then(|()| out.flush()) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::BrokenPipe => Ok(false),
        Err(_) => Err(log_write_err()),
    }
}

fn emit_initial_tail(
    file: &mut File,
    buf: &mut [u8],
    out: &mut dyn Write,
) -> Result<(u64, bool), PlatformError> {
    let end = file.metadata().map_err(|_| log_read_err())?.len();
    let window_start = end.saturating_sub(MAX_LOG_TAIL_BYTES);
    file.seek(SeekFrom::Start(window_start))
        .map_err(|_| log_read_err())?;

    let mut after_first_newline = window_start == 0;
    let mut line_starts = VecDeque::with_capacity(LOG_LINES + 1);
    if after_first_newline && window_start < end {
        line_starts.push_back(window_start);
    }

    let mut pos = window_start;
    while pos < end {
        let want = (end - pos).min(buf.len() as u64) as usize;
        let n = read_retry(file, &mut buf[..want])?;
        if n == 0 {
            break;
        }
        for (idx, &byte) in buf[..n].iter().enumerate() {
            if byte != b'\n' {
                continue;
            }
            let next_pos = pos + idx as u64 + 1;
            if !after_first_newline {
                after_first_newline = true;
                if next_pos < end {
                    line_starts.push_back(next_pos);
                }
            } else if next_pos < end {
                if line_starts.len() == LOG_LINES {
                    line_starts.pop_front();
                }
                line_starts.push_back(next_pos);
            }
        }
        pos += n as u64;
    }

    let scanned_end = pos;
    let Some(&emit_from) = line_starts.front() else {
        file.seek(SeekFrom::Start(scanned_end))
            .map_err(|_| log_read_err())?;
        return Ok((scanned_end, true));
    };

    file.seek(SeekFrom::Start(emit_from))
        .map_err(|_| log_read_err())?;
    let mut cursor = emit_from;
    while cursor < scanned_end {
        let want = (scanned_end - cursor).min(buf.len() as u64) as usize;
        let n = read_retry(file, &mut buf[..want])?;
        if n == 0 {
            break;
        }
        if !write_and_flush(out, &buf[..n])? {
            return Ok((cursor, false));
        }
        cursor += n as u64;
    }
    Ok((cursor, true))
}

fn drain_file(
    state: &mut FollowedLog,
    buf: &mut [u8],
    out: &mut dyn Write,
    stop: &AtomicBool,
) -> Result<bool, PlatformError> {
    while !stop.load(Ordering::Relaxed) {
        let n = read_retry(&mut state.file, buf)?;
        if n == 0 {
            return Ok(true);
        }
        if !write_and_flush(out, &buf[..n])? {
            return Ok(false);
        }
        state.offset += n as u64;
    }
    Ok(true)
}

fn follow_log_file(
    path: &Path,
    out: &mut dyn Write,
    stop: &AtomicBool,
    poll_interval: Duration,
) -> Result<(), PlatformError> {
    let mut buf = vec![0u8; LOG_FOLLOW_BUFFER_LEN];
    let mut current = if let Some(mut file) = open_log_if_present(path)? {
        let identity = file_identity(&file).map_err(|_| log_read_err())?;
        let (offset, keep_going) = emit_initial_tail(&mut file, &mut buf, out)?;
        if !keep_going {
            return Ok(());
        }
        Some(FollowedLog {
            file,
            identity,
            offset,
        })
    } else {
        None
    };

    while !stop.load(Ordering::Relaxed) {
        if let Some(state) = current.as_mut()
            && !drain_file(state, &mut buf, out, stop)?
        {
            return Ok(());
        }
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }

        match open_log_if_present(path)? {
            Some(new_file) => {
                let new_identity = file_identity(&new_file).map_err(|_| log_read_err())?;
                match current.as_mut() {
                    Some(state) if state.identity == new_identity => {
                        let len = state.file.metadata().map_err(|_| log_read_err())?.len();
                        if len < state.offset {
                            state
                                .file
                                .seek(SeekFrom::Start(0))
                                .map_err(|_| log_read_err())?;
                            state.offset = 0;
                            continue;
                        }
                    }
                    Some(state) => {
                        if !drain_file(state, &mut buf, out, stop)? {
                            return Ok(());
                        }
                        current = Some(FollowedLog {
                            file: new_file,
                            identity: new_identity,
                            offset: 0,
                        });
                        continue;
                    }
                    None => {
                        current = Some(FollowedLog {
                            file: new_file,
                            identity: new_identity,
                            offset: 0,
                        });
                        continue;
                    }
                }
            }
            None => {
                if let Some(state) = current.as_mut() {
                    let len = state.file.metadata().map_err(|_| log_read_err())?.len();
                    if len < state.offset {
                        state
                            .file
                            .seek(SeekFrom::Start(0))
                            .map_err(|_| log_read_err())?;
                        state.offset = 0;
                    }
                }
            }
        }

        std::thread::sleep(poll_interval);
    }
    Ok(())
}

fn open_scm(access: ServiceManagerAccess) -> Result<ScmManager, PlatformError> {
    ScmManager::local_computer(None::<&str>, access)
        .map_err(|_| service_err("failed to connect to Windows Service Control Manager"))
}

/// Extracts the absolute executable path from SCM's `lpBinaryPathName`,
/// accepting only an empty trailing command line or [`SERVICE_DISPATCH_ARG`].
fn extract_service_executable_path(binary_path_name: &OsStr) -> Result<PathBuf, PlatformError> {
    let invalid = || service_err("OpenCompute Windows service binary path is invalid");
    let raw = binary_path_name.to_str().ok_or_else(invalid)?;
    if raw.is_empty() || raw.contains('\0') {
        return Err(invalid());
    }

    let (exe, rest) = if let Some(after_open) = raw.strip_prefix('"') {
        let mut chars = after_open.chars().peekable();
        let mut exe = String::new();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            if ch == '\\' && chars.peek() == Some(&'"') {
                exe.push('"');
                chars.next();
            } else if ch == '"' {
                closed = true;
                break;
            } else {
                exe.push(ch);
            }
        }
        if !closed {
            return Err(invalid());
        }
        let rest: String = chars.collect();
        if !rest.is_empty() && !rest.starts_with(|c: char| c.is_ascii_whitespace()) {
            return Err(invalid());
        }
        (exe, rest)
    } else {
        if raw.contains('"') {
            return Err(invalid());
        }
        match raw.find(|c: char| c.is_ascii_whitespace()) {
            Some(idx) => (raw[..idx].to_owned(), raw[idx..].to_owned()),
            None => (raw.to_owned(), String::new()),
        }
    };

    let trailing = rest.trim();
    if !trailing.is_empty() && trailing != SERVICE_DISPATCH_ARG {
        return Err(invalid());
    }
    if exe.is_empty() || exe.contains('"') {
        return Err(invalid());
    }
    let path = PathBuf::from(&exe);
    if !path.is_absolute() {
        return Err(invalid());
    }
    Ok(path)
}

fn install_system_service(ocd_path: &Path) -> Result<(), PlatformError> {
    let scm = open_scm(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?;
    let info = ServiceInfo {
        name: OsString::from(SYSTEM_SERVICE_NAME),
        display_name: OsString::from(SYSTEM_SERVICE_DISPLAY_NAME),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: ocd_path.to_path_buf(),
        launch_arguments: vec![OsString::from(SERVICE_DISPATCH_ARG)],
        dependencies: Vec::new(),
        account_name: Some(OsString::from(SYSTEM_SERVICE_ACCOUNT)),
        account_password: None,
    };
    let access = ServiceAccess::CHANGE_CONFIG | ServiceAccess::QUERY_CONFIG | ServiceAccess::START;
    let service = match scm.open_service(SYSTEM_SERVICE_NAME, access) {
        Ok(existing) => {
            existing
                .change_config(&info)
                .map_err(|_| service_err("failed to update OpenCompute Windows service"))?;
            existing
        }
        Err(_) => scm
            .create_service(&info, access)
            .map_err(|_| service_err("failed to create OpenCompute Windows service"))?,
    };
    service
        .set_config_service_sid_info(ServiceSidType::Unrestricted)
        .map_err(|_| service_err("failed to configure OpenCompute service SID type"))?;
    let failure_actions = ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(3600)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![
            ServiceAction {
                action_type: ServiceActionType::Restart,
                delay: Duration::from_secs(5),
            },
            ServiceAction {
                action_type: ServiceActionType::Restart,
                delay: Duration::from_secs(15),
            },
            ServiceAction {
                action_type: ServiceActionType::Restart,
                delay: Duration::from_secs(30),
            },
            ServiceAction {
                action_type: ServiceActionType::None,
                delay: Duration::default(),
            },
        ]),
    };
    service
        .update_failure_actions(failure_actions)
        .map_err(|_| service_err("failed to configure OpenCompute service recovery actions"))?;
    Ok(())
}

fn wait_scm_state(
    service: &windows_service::service::Service,
    wanted: ServiceState,
    timeout: Duration,
) -> Result<(), PlatformError> {
    let deadline = Instant::now() + timeout;
    loop {
        let status = service
            .query_status()
            .map_err(|_| service_err("failed to query OpenCompute service status"))?;
        if status.current_state == wanted {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(service_err(
                "OpenCompute Windows service did not reach the requested state",
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn install_user_task(ocd_path: &Path) -> Result<(), PlatformError> {
    let sid = open_compute_host::current_user_sid()
        .map_err(|_| service_err("failed to resolve current Windows user SID"))?;
    let task_name = format!("{SYSTEM_SERVICE_NAME}-{sid}");
    let xml = render_user_task_xml(&sid, ocd_path)?;
    // Encode as UTF-16LE with BOM as required by schtasks.exe /XML.
    let mut temp = tempfile::Builder::new()
        .prefix("ocd-task-")
        .suffix(".xml")
        .tempfile()
        .map_err(|_| service_err("failed to create temporary Task Scheduler XML"))?;
    let mut bytes = Vec::with_capacity(2 + xml.len() * 2);
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    for unit in xml.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    temp.write_all(&bytes)
        .and_then(|()| temp.flush())
        .map_err(|_| service_err("failed to write Task Scheduler XML"))?;
    // Close the open File handle before schtasks.exe reads the XML while keeping delete-on-drop.
    let temp_path = temp.into_temp_path();
    let xml_path = temp_path.to_string_lossy().into_owned();
    schtasks(&["/Create", "/TN", &task_name, "/XML", &xml_path, "/F"])
}

const TASK_STATE_RUNNING: u32 = 4;
const QUERY_TASK_STATE_SCRIPT: &str = concat!(
    "try { $t = Get-ScheduledTask -TaskPath '\\' -TaskName $env:OC_TASK_NAME -ErrorAction Stop; ",
    "if ($null -ne $t) { [int]$t.State } } ",
    "catch { if ($_.CategoryInfo.Category -eq 'ObjectNotFound' ",
    "-and $_.FullyQualifiedErrorId -like 'CmdletizationQuery_NotFound*,Get-ScheduledTask') ",
    "{ exit 0 } [Console]::Error.WriteLine($_.Exception.Message); exit 1 }",
);

fn query_user_task_state(task: &str) -> Result<Option<u32>, PlatformError> {
    // Query TaskPath '\' and return numeric MSFT_ScheduledTask.State (4 = Running).
    // Only Get-ScheduledTask's unlocalized missing-task error exits 0; missing cmdlets,
    // module failures, access errors, and other cmdlet NotFound errors fail closed.
    // The task name is passed through the environment to avoid script interpolation.
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            QUERY_TASK_STATE_SCRIPT,
        ])
        .env("OC_TASK_NAME", task)
        .output()
        .map_err(|_| service_err("failed to invoke powershell.exe"))?;
    if !output.status.success() {
        return Err(service_err("failed to query OpenCompute scheduled task"));
    }
    let stdout = std::str::from_utf8(&output.stdout)
        .map_err(|_| service_err("OpenCompute scheduled task state output is not UTF-8"))?;
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    trimmed
        .parse::<u32>()
        .map(Some)
        .map_err(|_| service_err("failed to parse OpenCompute scheduled task state"))
}

fn user_task_is_running(task: &str) -> Result<bool, PlatformError> {
    Ok(query_user_task_state(task)? == Some(TASK_STATE_RUNNING))
}

fn user_task_name() -> Result<String, PlatformError> {
    let sid = open_compute_host::current_user_sid()
        .map_err(|_| service_err("failed to resolve current Windows user SID"))?;
    Ok(format!("{SYSTEM_SERVICE_NAME}-{sid}"))
}

fn user_daemon_running(root: &Path) -> bool {
    crate::run::daemon_control::exchange(root, &crate::run::daemon_control::ControlRequest::List)
        .is_ok_and(|response| response.ok)
}

fn schtasks(args: &[&str]) -> Result<(), PlatformError> {
    let status = Command::new("schtasks.exe")
        .args(args)
        .status()
        .map_err(|_| service_err("failed to invoke schtasks.exe"))?;
    if status.success() {
        Ok(())
    } else {
        Err(service_err("schtasks.exe command failed"))
    }
}

pub(crate) fn render_user_task_xml(sid: &str, ocd_path: &Path) -> Result<String, PlatformError> {
    if !ocd_path.is_absolute() {
        return Err(service_err("service executable path must be absolute"));
    }
    let work_dir: PathBuf = ocd_path
        .parent()
        .ok_or_else(|| service_err("service executable path has no parent directory"))?
        .to_path_buf();
    let exe = xml_escape(&ocd_path.to_string_lossy());
    let work_dir = xml_escape(&work_dir.to_string_lossy());
    let sid = xml_escape(sid);
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{sid}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{sid}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>3</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe}</Command>
      <Arguments>run</Arguments>
      <WorkingDirectory>{work_dir}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#
    ))
}

fn service_err(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::PlatformUnavailable, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::sync::mpsc;

    struct ChannelWriter {
        tx: mpsc::Sender<Vec<u8>>,
    }

    impl Write for ChannelWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.tx
                .send(buf.to_vec())
                .map_err(|_| std::io::Error::from(ErrorKind::BrokenPipe))?;
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn wait_for_output(rx: &mpsc::Receiver<Vec<u8>>, collected: &mut Vec<u8>, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !String::from_utf8_lossy(collected).contains(needle) {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or_else(|| {
                    panic!(
                        "timed out waiting for {needle:?}; collected={:?}",
                        String::from_utf8_lossy(collected)
                    )
                });
            let chunk = rx
                .recv_timeout(remaining)
                .expect("follow thread closed output channel before expected bytes arrived");
            collected.extend_from_slice(&chunk);
        }
    }

    #[test]
    fn renders_user_task_xml_without_passwords_or_timeouts() {
        let xml = render_user_task_xml(
            "S-1-5-21-1000-2000-3000-1001",
            Path::new(r"C:\Users\dev\bin\ocd.exe"),
        )
        .unwrap();
        assert!(xml.contains("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(xml.contains("<Interval>PT1M</Interval>"));
        assert!(xml.contains("<Count>3</Count>"));
        assert!(xml.contains(r"<Command>C:\Users\dev\bin\ocd.exe</Command>"));
        assert!(xml.contains("<Arguments>run</Arguments>"));
        assert!(xml.contains(r"<WorkingDirectory>C:\Users\dev\bin</WorkingDirectory>"));
        assert!(!xml.contains("Password"));
    }

    #[test]
    fn follow_log_emits_bounded_tail_and_streams_appends() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("ocd.log");
        let mut initial = String::new();
        for i in 0..120 {
            initial.push_str(&format!("line-{i:03}\n"));
        }
        std::fs::write(&path, &initial).unwrap();

        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let follow_path = path.clone();
        let handle = std::thread::spawn(move || {
            let mut writer = ChannelWriter { tx };
            follow_log_file(
                &follow_path,
                &mut writer,
                &stop_thread,
                Duration::from_millis(15),
            )
        });

        let mut collected = Vec::new();
        wait_for_output(&rx, &mut collected, "line-119\n");
        let initial_text = String::from_utf8(collected.clone()).unwrap();
        assert!(!initial_text.contains("line-019\n"));
        assert!(initial_text.starts_with("line-020\n"));

        let mut writer = OpenOptions::new().append(true).open(&path).unwrap();
        writer.write_all(b"appended-1\n").unwrap();
        writer.flush().unwrap();
        writer.write_all(b"appended-2\n").unwrap();
        writer.flush().unwrap();

        wait_for_output(&rx, &mut collected, "appended-2\n");
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap().unwrap();

        let full = String::from_utf8(collected).unwrap();
        assert!(full.ends_with("line-119\nappended-1\nappended-2\n"));
    }

    #[test]
    fn follow_log_rewinds_after_in_place_truncation() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("ocd.log");
        std::fs::write(&path, "initial-longer-entry-0123456789\n").unwrap();

        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let follow_path = path.clone();
        let handle = std::thread::spawn(move || {
            let mut writer = ChannelWriter { tx };
            follow_log_file(
                &follow_path,
                &mut writer,
                &stop_thread,
                Duration::from_millis(15),
            )
        });

        let mut collected = Vec::new();
        wait_for_output(&rx, &mut collected, "initial-longer-entry-0123456789\n");

        let mut file = OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(0).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(b"after-trunc\n").unwrap();
        file.flush().unwrap();
        drop(file);

        wait_for_output(&rx, &mut collected, "after-trunc\n");
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap().unwrap();

        let full = String::from_utf8(collected).unwrap();
        assert!(full.contains("initial-longer-entry-0123456789\nafter-trunc\n"));
    }

    #[test]
    fn follow_log_drains_old_and_follows_replaced_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("ocd.log");
        let rotated = dir.path().join("ocd.log.1");
        let replacement = dir.path().join("ocd.log.new");
        std::fs::write(&path, "old-1\n").unwrap();

        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let follow_path = path.clone();
        let handle = std::thread::spawn(move || {
            let mut writer = ChannelWriter { tx };
            follow_log_file(
                &follow_path,
                &mut writer,
                &stop_thread,
                Duration::from_millis(15),
            )
        });

        let mut collected = Vec::new();
        wait_for_output(&rx, &mut collected, "old-1\n");

        // Move-aside + recreate rotation: final bytes written to moved file must still drain.
        std::fs::rename(&path, &rotated).unwrap();
        let mut old_writer = OpenOptions::new().append(true).open(&rotated).unwrap();
        old_writer.write_all(b"old-final\n").unwrap();
        old_writer.flush().unwrap();
        drop(old_writer);
        std::fs::write(&path, "new-1\n").unwrap();

        wait_for_output(&rx, &mut collected, "new-1\n");

        // Atomic rename-over replacement must also switch to the new file identity.
        std::fs::write(&replacement, "atomic-1\n").unwrap();
        std::fs::rename(&replacement, &path).unwrap();

        wait_for_output(&rx, &mut collected, "atomic-1\n");
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap().unwrap();

        let full = String::from_utf8(collected).unwrap();
        let old_pos = full.find("old-final\n").expect("old-final drained");
        let new_pos = full.find("new-1\n").expect("new-1 streamed");
        let atomic_pos = full.find("atomic-1\n").expect("atomic-1 streamed");
        assert!(old_pos < new_pos);
        assert!(new_pos < atomic_pos);
    }

    #[test]
    fn follow_log_waits_for_missing_file_and_starts_at_zero() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("ocd.log");

        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let follow_path = path.clone();
        let handle = std::thread::spawn(move || {
            let mut writer = ChannelWriter { tx };
            follow_log_file(
                &follow_path,
                &mut writer,
                &stop_thread,
                Duration::from_millis(15),
            )
        });

        std::thread::sleep(Duration::from_millis(60));
        assert!(rx.try_recv().is_err());

        std::fs::write(&path, "created-0\ncreated-1\n").unwrap();

        let mut collected = Vec::new();
        wait_for_output(&rx, &mut collected, "created-1\n");
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap().unwrap();

        assert_eq!(
            String::from_utf8(collected).unwrap(),
            "created-0\ncreated-1\n"
        );
    }

    #[test]
    fn follow_log_rejects_directory_and_reparse_point() {
        let dir = tempfile::TempDir::new().unwrap();
        let stop = AtomicBool::new(false);
        let mut out = Vec::new();

        // Directory is not a regular file and must fail closed.
        let subdir = dir.path().join("log-dir");
        std::fs::create_dir(&subdir).unwrap();
        assert!(follow_log_file(&subdir, &mut out, &stop, Duration::from_millis(10)).is_err());

        // Non-elevated directory junction (reparse point) must fail closed, both
        // directly and when traversed as a parent component.
        let target_dir = dir.path().join("target-dir");
        std::fs::create_dir(&target_dir).unwrap();
        std::fs::write(target_dir.join("ocd.log"), "secret\n").unwrap();
        let junction = dir.path().join("junction");
        let status = Command::new("cmd.exe")
            .args([
                "/C",
                "mklink",
                "/J",
                &junction.to_string_lossy(),
                &target_dir.to_string_lossy(),
            ])
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
        assert!(follow_log_file(&junction, &mut out, &stop, Duration::from_millis(10)).is_err());
        assert!(
            follow_log_file(
                &junction.join("ocd.log"),
                &mut out,
                &stop,
                Duration::from_millis(10),
            )
            .is_err()
        );

        // Also test a file symlink when the host permits creating one without elevation.
        let real_file = dir.path().join("real.log");
        std::fs::write(&real_file, "secret\n").unwrap();
        let link_file = dir.path().join("link.log");
        match std::os::windows::fs::symlink_file(&real_file, &link_file) {
            Ok(()) => {
                assert!(
                    follow_log_file(&link_file, &mut out, &stop, Duration::from_millis(10))
                        .is_err()
                );
            }
            Err(err) if err.raw_os_error() == Some(1314) => {}
            Err(err) => panic!("unexpected symlink_file error: {err}"),
        }
        assert!(out.is_empty());
    }

    #[test]
    fn extract_service_executable_path_parses_valid_and_rejects_corrupt_forms() {
        assert_eq!(
            extract_service_executable_path(OsStr::new(
                r#""C:\Program Files\OpenCompute\ocd.exe" __windows-service-v1"#
            ))
            .unwrap(),
            PathBuf::from(r"C:\Program Files\OpenCompute\ocd.exe")
        );
        assert_eq!(
            extract_service_executable_path(OsStr::new(
                r"C:\OpenCompute\ocd.exe __windows-service-v1"
            ))
            .unwrap(),
            PathBuf::from(r"C:\OpenCompute\ocd.exe")
        );
        assert_eq!(
            extract_service_executable_path(OsStr::new(
                r#""C:\Program Files\OpenCompute\ocd.exe""#
            ))
            .unwrap(),
            PathBuf::from(r"C:\Program Files\OpenCompute\ocd.exe")
        );
        assert_eq!(
            extract_service_executable_path(OsStr::new(r"C:\OpenCompute\ocd.exe")).unwrap(),
            PathBuf::from(r"C:\OpenCompute\ocd.exe")
        );

        let rejected = [
            "",
            r#""""#,
            r#""" __windows-service-v1"#,
            r"ocd.exe",
            r"bin\ocd.exe __windows-service-v1",
            r"\OpenCompute\ocd.exe",
            r"C:ocd.exe",
            r#""C:\Program Files\OpenCompute\ocd.exe" --other"#,
            r"C:\OpenCompute\ocd.exe --other",
            r#""C:\Program Files\OpenCompute\ocd.exe" __windows-service-v1 __windows-service-v1"#,
            r#""C:\Program Files\OpenCompute\ocd.exe"__windows-service-v1"#,
            r#""C:\Program Files\OpenCompute\ocd.exe"#,
            r#""\"C:\Program Files\OpenCompute\ocd.exe\" __windows-service-v1" __windows-service-v1"#,
            r#""\"C:\Program Files\OpenCompute\ocd.exe\"""#,
            r#"C:\OpenCompute\"ocd.exe"#,
            r"C:\OpenCompute\ocd.exe\0bad",
        ];
        for raw in rejected {
            let input = if raw == r"C:\OpenCompute\ocd.exe\0bad" {
                "C:\\OpenCompute\\ocd.exe\0bad"
            } else {
                raw
            };
            assert!(
                extract_service_executable_path(OsStr::new(input)).is_err(),
                "expected rejection for {input:?}"
            );
        }
    }

    #[test]
    fn query_user_task_state_treats_only_missing_task_as_none() {
        assert_eq!(
            query_user_task_state("OpenCompute-DefinitelyMissing-UnitTest-99999").unwrap(),
            None
        );

        let (_, catch_block) = QUERY_TASK_STATE_SCRIPT
            .split_once("} catch {")
            .expect("QUERY_TASK_STATE_SCRIPT must contain a catch block");
        let missing_cmdlet_script = format!(
            "try {{ Get-ScheduledTaskMissingCmdletProbe -ErrorAction Stop }} catch {{{catch_block}"
        );
        let output = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &missing_cmdlet_script,
            ])
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "missing cmdlet must fail instead of exiting 0; stdout={:?} stderr={:?}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
