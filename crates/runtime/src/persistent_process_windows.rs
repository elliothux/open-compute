//! Supervised long-lived Windows execution of an already-opened host executable.

use crate::process::{ExecImage, VerifiedLaunchImage, exec_image_for_windows};
use crate::supervisor::logs::LogCollector;
use crate::supervisor::owner::{ChildHandle, OwnerCompletion, OwnerRegistry};
use open_compute_core::{ErrorCode, PlatformError, Redactor};
use std::ffi::OsString;
use std::fs::File;
use std::os::windows::io::OwnedHandle;
use std::path::PathBuf;
use std::time::Duration;
use win_custody::{Job, JobLimits, Launch, anonymous_pipe, null_device};

/// Exact launch inputs for one supervised long-lived host child.
#[derive(Debug)]
pub struct PersistentHostProcessSpec {
    /// Argument vector excluding argv[0].
    pub args: Vec<OsString>,
    /// Complete environment; the parent environment is always cleared.
    pub environment: Vec<(OsString, OsString)>,
    /// Private working directory selected by the owning domain.
    pub working_directory: PathBuf,
    /// Optional explicit handle passed as child `STD_INPUT_HANDLE` instead of `NUL`.
    pub stdin_handle: Option<OwnedHandle>,
    /// Private owned handles inherited explicitly via `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`
    /// and exposed to the child under the given environment variable names.
    pub private_handles: Vec<(OwnedHandle, OsString)>,
    /// Optional private drain pipe read end handed to the child via the given env key.
    pub drain_handle_env: Option<OsString>,
    /// Private crash-recovery lease path.
    pub lease_path: PathBuf,
    /// Exact-value redactor applied to bounded child logs.
    pub redactor: Redactor,
}

/// Unique owner of a long-lived verified host Job Object tree.
pub struct PersistentHostProcess {
    handle: Option<ChildHandle>,
    process_handle: Option<OwnedHandle>,
    lease_path: PathBuf,
    _image: ExecImage,
}

/// Sanitized completion state for a reaped persistent host process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PersistentHostProcessOutcome {
    /// Normal process exit code, when available.
    pub exit_code: Option<i32>,
    /// Terminating signal (always `None` on Windows).
    pub signal: Option<i32>,
    /// Whether either bounded log reader failed.
    pub reader_failed: bool,
}

impl std::fmt::Debug for PersistentHostProcess {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PersistentHostProcess")
            .field("running", &self.is_running())
            .finish_non_exhaustive()
    }
}

impl PersistentHostProcess {
    /// Spawn the exact opened executable inside an anonymous kill-on-close Job Object.
    pub fn spawn(
        image: &VerifiedLaunchImage,
        spec: PersistentHostProcessSpec,
    ) -> Result<Self, PlatformError> {
        Self::spawn_with_handle_pair_arg(image, spec, None)
    }

    /// Spawn with an optional pair of explicitly inherited handles appended to
    /// argv as `<flag><handle1>,<handle2>`.
    pub(crate) fn spawn_with_handle_pair_arg(
        image: &VerifiedLaunchImage,
        spec: PersistentHostProcessSpec,
        handle_pair_arg: Option<(String, OwnedHandle, OwnedHandle)>,
    ) -> Result<Self, PlatformError> {
        let launch_image = exec_image_for_windows(
            &image.file,
            image.verified_path.as_deref(),
            Some(&spec.lease_path),
            Some(&spec.working_directory),
            !image.resources.is_empty(),
        )?;
        launch_image.stage_resources(&image.resources)?;

        let job = Job::create(&JobLimits::new().kill_on_close(true)).map_err(|_| invalid())?;
        let stdin_null = if spec.stdin_handle.is_none() {
            Some(null_device().map_err(|_| invalid())?)
        } else {
            None
        };
        let (stdout_parent, stdout_child) = anonymous_pipe().map_err(|_| invalid())?;
        let (stderr_parent, stderr_child) = anonymous_pipe().map_err(|_| invalid())?;

        let mut args = spec.args;
        let mut launch = Launch::new(&launch_image.program);
        launch
            .env_clear()
            .current_dir(&spec.working_directory)
            .stdout(&stdout_child)
            .stderr(&stderr_child);
        if let Some(stdin) = &spec.stdin_handle {
            launch.stdin(stdin);
        } else if let Some(null) = &stdin_null {
            launch.stdin(null);
        }
        for (k, v) in &spec.environment {
            launch.env(k, v);
        }
        for (handle, env_key) in &spec.private_handles {
            let value = launch.inherit(handle).map_err(|_| invalid())?;
            launch.env(env_key, value.to_string());
        }
        if let Some((ref flag, ref first, ref second)) = handle_pair_arg {
            let first_value = launch.inherit(first).map_err(|_| invalid())?;
            let second_value = launch.inherit(second).map_err(|_| invalid())?;
            args.push(OsString::from(format!(
                "{flag}{first_value},{second_value}"
            )));
        }
        launch.args(&args);
        let (drain_child, drain_parent) = if let Some(env_key) = &spec.drain_handle_env {
            let (read_end, write_end) = anonymous_pipe().map_err(|_| invalid())?;
            let value = launch.inherit(&read_end).map_err(|_| invalid())?;
            launch.env(env_key, value.to_string());
            (Some(read_end), Some(write_end))
        } else {
            (None, None)
        };

        let process = launch.spawn_in_job(&job).map_err(|_| invalid())?;
        drop(stdin_null);
        drop(spec.stdin_handle);
        drop(stdout_child);
        drop(stderr_child);
        drop(drain_child);
        drop(handle_pair_arg);

        let process_handle = std::os::windows::io::AsHandle::as_handle(&process)
            .try_clone_to_owned()
            .map_err(|_| {
                let _ = job.terminate(1);
                invalid()
            })?;

        let pid_u32 = process.pid().map_err(|_| {
            let _ = job.terminate(1);
            invalid()
        })?;
        let pid = i32::try_from(pid_u32).map_err(|_| {
            let _ = job.terminate(1);
            invalid()
        })?;
        if let Err(error) = crate::lease::write_lease(&spec.lease_path, pid) {
            let _ = job.terminate(1);
            let _ = process.wait(Some(Duration::from_secs(2)));
            return Err(error);
        }
        let owners = OwnerRegistry::default();
        let handle = ChildHandle::start_windows(
            job,
            process,
            drain_parent,
            pid,
            Some(File::from(stdout_parent)),
            Some(File::from(stderr_parent)),
            LogCollector::new(Some(spec.redactor.clone())),
            LogCollector::new(Some(spec.redactor)),
            &owners,
        )
        .inspect_err(|_| {
            let _ = crate::lease::clear_lease(&spec.lease_path);
        })?;
        Ok(Self {
            handle: Some(handle),
            process_handle: Some(process_handle),
            lease_path: spec.lease_path,
            _image: launch_image,
        })
    }

    /// Recover the process recorded in the lease.
    pub fn recover_orphan(lease_path: &std::path::Path) -> Result<(), PlatformError> {
        crate::lease::recover_orphans(lease_path).map(|_| ())
    }

    /// Return whether the supervised leader is still running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.handle.as_ref().is_some_and(ChildHandle::leader_alive)
    }

    /// Return the supervised leader PID.
    #[must_use]
    pub fn pid(&self) -> i32 {
        self.handle.as_ref().map_or(0, |handle| handle.pid)
    }

    /// Return a borrowed handle to the supervised leader process.
    #[must_use]
    pub fn process_handle(&self) -> Option<std::os::windows::io::BorrowedHandle<'_>> {
        self.process_handle
            .as_ref()
            .map(std::os::windows::io::AsHandle::as_handle)
    }

    /// Wait until the owner has reaped an exited child.
    pub async fn wait_exited(&self) {
        if let Some(handle) = &self.handle {
            handle.wait_reaped().await;
        }
    }

    /// Stop, force-stop if needed, and reap the complete process tree.
    pub async fn shutdown(
        mut self,
        grace: Duration,
        kill_after: Duration,
    ) -> PersistentHostProcessOutcome {
        let completion = if let Some(handle) = self.handle.take() {
            Some(handle.shutdown(grace, kill_after).await)
        } else {
            None
        };
        drop(self.process_handle.take());
        let _ = crate::lease::clear_lease(&self.lease_path);
        PersistentHostProcessOutcome {
            exit_code: completion.as_ref().and_then(OwnerCompletion::exit_code),
            signal: completion.as_ref().and_then(OwnerCompletion::signal),
            reader_failed: completion.is_some_and(|value| value.reader_failed),
        }
    }
}

fn invalid() -> PlatformError {
    PlatformError::new(
        ErrorCode::RuntimeInvalid,
        "failed to start supervised host process",
    )
}
