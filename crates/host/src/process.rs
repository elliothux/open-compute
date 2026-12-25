//! Process-tree containment with cleared environments and explicit handle
//! inheritance.
//!
//! - On Windows, spawns inside an anonymous Job Object with
//!   `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` via `PROC_THREAD_ATTRIBUTE_JOB_LIST`
//!   (nested-job compatible) and restricts handle inheritance via
//!   `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`.
//! - On Unix, spawns into its own process group and terminates the group with
//!   `SIGTERM` followed by `SIGKILL`.

use crate::path::validate_host_path_syntax;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::io::OwnedHandle;

/// Optional resource limits applied to a spawned [`ChildTree`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ResourceLimits {
    /// Maximum committed memory in bytes for the process tree (enforced via Job
    /// Object limits on Windows).
    pub max_memory_bytes: Option<usize>,
    /// Maximum user-mode CPU time in seconds for the process tree (enforced via
    /// Job Object limits on Windows).
    pub max_cpu_seconds: Option<u64>,
}

/// Standard stream wiring for a [`SpawnSpec`].
#[derive(Debug, Default)]
pub enum ChildStdio {
    /// Redirect to the null device (`NUL` on Windows, `/dev/null` on Unix).
    #[default]
    Null,
    /// Create a fresh anonymous pipe whose parent end is returned from
    /// [`ChildTree`].
    Piped,
    /// Attach an existing file or pipe handle explicitly.
    File(File),
}

/// Specification for spawning a contained [`ChildTree`].
///
/// The child never inherits the parent's environment; only entries added via
/// [`Self::env`] or [`Self::envs`] are passed.
#[derive(Debug)]
pub struct SpawnSpec {
    executable: PathBuf,
    args: Vec<OsString>,
    current_dir: PathBuf,
    env: Vec<(OsString, OsString)>,
    stdin: ChildStdio,
    stdout: ChildStdio,
    stderr: ChildStdio,
    limits: ResourceLimits,
    #[cfg(windows)]
    inherited_env_handles: Vec<(OsString, OwnedHandle)>,
}

impl SpawnSpec {
    /// Builds a spawn specification with an explicit executable path, private
    /// working directory, null standard streams, and an empty environment.
    pub fn new(executable: impl Into<PathBuf>, current_dir: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
            args: Vec::new(),
            current_dir: current_dir.into(),
            env: Vec::new(),
            stdin: ChildStdio::Null,
            stdout: ChildStdio::Null,
            stderr: ChildStdio::Null,
            limits: ResourceLimits::default(),
            #[cfg(windows)]
            inherited_env_handles: Vec::new(),
        }
    }

    /// Appends one argument.
    pub fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.args.push(arg.as_ref().to_owned());
        self
    }

    /// Appends multiple arguments.
    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|arg| arg.as_ref().to_owned()));
        self
    }

    /// Adds one variable to the child's cleared environment.
    pub fn env(&mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> &mut Self {
        self.env
            .push((key.as_ref().to_owned(), value.as_ref().to_owned()));
        self
    }

    /// Adds multiple variables to the child's cleared environment.
    pub fn envs<I, K, V>(&mut self, vars: I) -> &mut Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        self.env.extend(
            vars.into_iter()
                .map(|(k, v)| (k.as_ref().to_owned(), v.as_ref().to_owned())),
        );
        self
    }

    /// Configures the child's standard input.
    pub fn stdin(&mut self, stdio: ChildStdio) -> &mut Self {
        self.stdin = stdio;
        self
    }

    /// Configures the child's standard output.
    pub fn stdout(&mut self, stdio: ChildStdio) -> &mut Self {
        self.stdout = stdio;
        self
    }

    /// Configures the child's standard error.
    pub fn stderr(&mut self, stdio: ChildStdio) -> &mut Self {
        self.stderr = stdio;
        self
    }

    /// Sets optional resource limits for the child tree.
    pub fn limits(&mut self, limits: ResourceLimits) -> &mut Self {
        self.limits = limits;
        self
    }

    /// Explicitly inherits `handle` via `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` and
    /// sets environment variable `env_key` to the numeric handle value visible
    /// in the child process.
    #[cfg(windows)]
    pub fn inherit_handle_env(
        &mut self,
        env_key: impl AsRef<OsStr>,
        handle: OwnedHandle,
    ) -> &mut Self {
        self.inherited_env_handles
            .push((env_key.as_ref().to_owned(), handle));
        self
    }

    fn validate(&self) -> io::Result<()> {
        validate_abs_path(&self.executable, "executable")?;
        validate_abs_path(&self.current_dir, "working directory")?;
        if self.limits.max_memory_bytes == Some(0) || self.limits.max_cpu_seconds == Some(0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "resource limits must be greater than zero",
            ));
        }
        Ok(())
    }
}

fn validate_abs_path(path: &Path, label: &str) -> io::Result<()> {
    validate_host_path_syntax(path)?;
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{label} path must be absolute"),
        ));
    }
    Ok(())
}

/// Exit status observed for a [`ChildTree`] root process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChildCompletion {
    /// Exit code reported by the operating system, if available.
    pub code: Option<u32>,
    /// Termination signal on Unix, if terminated by a signal.
    #[cfg(unix)]
    pub signal: Option<i32>,
    /// Whether shutdown escalated to forceful tree termination.
    pub forced: bool,
}

/// Owned handle to a contained child process tree.
///
/// Dropping a live `ChildTree` terminates the entire tree and performs a
/// bounded reap wait.
#[derive(Debug)]
pub struct ChildTree {
    inner: PlatformChild,
    pid: u32,
    stdin: Option<File>,
    stdout: Option<File>,
    stderr: Option<File>,
    completion: Option<ChildCompletion>,
}

impl ChildTree {
    /// Spawns a new contained child process tree from `spec`.
    pub fn spawn(spec: SpawnSpec) -> io::Result<Self> {
        spec.validate()?;
        platform_spawn(spec)
    }

    /// Returns the root child process ID for diagnostics only.
    ///
    /// Lifecycle operations never reopen by PID.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Borrows the live Windows process handle for handle duplication.
    #[cfg(windows)]
    pub fn process_handle(&self) -> Option<std::os::windows::io::BorrowedHandle<'_>> {
        Some(self.inner.process_handle())
    }

    /// Takes ownership of the piped standard input stream, if any.
    pub fn take_stdin(&mut self) -> Option<File> {
        self.stdin.take()
    }

    /// Takes ownership of the piped standard output stream, if any.
    pub fn take_stdout(&mut self) -> Option<File> {
        self.stdout.take()
    }

    /// Takes ownership of the piped standard error stream, if any.
    pub fn take_stderr(&mut self) -> Option<File> {
        self.stderr.take()
    }

    /// Checks whether the root process has exited without blocking.
    pub fn try_wait(&mut self) -> io::Result<Option<ChildCompletion>> {
        if let Some(done) = self.completion {
            return Ok(Some(done));
        }
        let observed = self.inner.try_wait()?;
        if let Some(done) = observed {
            self.completion = Some(done);
        }
        Ok(observed)
    }

    /// Waits up to `timeout` for the root process to exit.
    pub fn wait(&mut self, timeout: Duration) -> io::Result<Option<ChildCompletion>> {
        if let Some(done) = self.completion {
            return Ok(Some(done));
        }
        let observed = self.inner.wait(timeout)?;
        if let Some(done) = observed {
            self.completion = Some(done);
        }
        Ok(observed)
    }

    /// Attempts graceful shutdown up to `grace` (closing stdin first), then
    /// escalates to forceful tree termination and waits up to `kill_after`.
    pub fn shutdown(
        &mut self,
        grace: Duration,
        kill_after: Duration,
    ) -> io::Result<ChildCompletion> {
        drop(self.stdin.take());
        if let Some(done) = self.completion {
            return Ok(done);
        }
        let done = self.inner.shutdown(grace, kill_after)?;
        self.completion = Some(done);
        Ok(done)
    }

    /// Immediately terminates the entire process tree and waits up to
    /// `kill_after` for the root process to exit.
    pub fn terminate(&mut self, kill_after: Duration) -> io::Result<ChildCompletion> {
        drop(self.stdin.take());
        if let Some(done) = self.completion {
            return Ok(done);
        }
        let done = self.inner.terminate(kill_after)?;
        self.completion = Some(done);
        Ok(done)
    }
}

impl Drop for ChildTree {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if self.completion.is_none() {
            let _ = self.inner.terminate_on_drop();
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::{ChildCompletion, ChildStdio, ChildTree, SpawnSpec};
    use std::fs::File;
    use std::io;
    use std::os::windows::io::OwnedHandle;
    use std::time::Duration;
    use win_custody::{
        Job, JobLimits, Launch, Process, ProcessAccess, WaitOutcome, anonymous_pipe, null_device,
    };

    #[derive(Debug)]
    pub(super) struct PlatformChild {
        job: Option<Job>,
        process: Process,
    }

    fn resolve_stdio(stdio: ChildStdio, is_input: bool) -> io::Result<(OwnedHandle, Option<File>)> {
        match stdio {
            ChildStdio::Null => Ok((null_device()?, None)),
            ChildStdio::Piped => {
                let (read_end, write_end) = anonymous_pipe()?;
                if is_input {
                    Ok((read_end, Some(File::from(write_end))))
                } else {
                    Ok((write_end, Some(File::from(read_end))))
                }
            }
            ChildStdio::File(file) => Ok((OwnedHandle::from(file), None)),
        }
    }

    pub(super) fn platform_spawn(spec: SpawnSpec) -> io::Result<ChildTree> {
        let mut limits = JobLimits::new().kill_on_close(true);
        if let Some(bytes) = spec.limits.max_memory_bytes {
            limits = limits.job_memory(bytes);
        }
        if let Some(secs) = spec.limits.max_cpu_seconds {
            limits = limits.job_user_time(Duration::from_secs(secs));
        }
        let job = Job::create(&limits)?;

        let (stdin_child, stdin_parent) = resolve_stdio(spec.stdin, true)?;
        let (stdout_child, stdout_parent) = resolve_stdio(spec.stdout, false)?;
        let (stderr_child, stderr_parent) = resolve_stdio(spec.stderr, false)?;

        let mut launch = Launch::new(&spec.executable);
        launch
            .args(&spec.args)
            .current_dir(&spec.current_dir)
            .env_clear()
            .stdin(&stdin_child)
            .stdout(&stdout_child)
            .stderr(&stderr_child);

        for (key, value) in &spec.env {
            launch.env(key, value);
        }
        for (env_key, handle) in &spec.inherited_env_handles {
            let value = launch.inherit(handle)?;
            launch.env(env_key, value.to_string());
        }

        let process = launch.spawn_in_job(&job)?;
        // Drop child ends immediately so pipe EOF is observable by parent and child.
        drop(stdin_child);
        drop(stdout_child);
        drop(stderr_child);

        let pid = process.pid()?;
        Ok(ChildTree {
            inner: PlatformChild {
                job: Some(job),
                process,
            },
            pid,
            stdin: stdin_parent,
            stdout: stdout_parent,
            stderr: stderr_parent,
            completion: None,
        })
    }

    impl PlatformChild {
        pub(super) fn process_handle(&self) -> std::os::windows::io::BorrowedHandle<'_> {
            use std::os::windows::io::AsHandle;
            self.process.as_handle()
        }

        pub(super) fn try_wait(&mut self) -> io::Result<Option<ChildCompletion>> {
            Ok(self.process.exit_code()?.map(|code| ChildCompletion {
                code: Some(code),
                forced: false,
            }))
        }

        pub(super) fn wait(&mut self, timeout: Duration) -> io::Result<Option<ChildCompletion>> {
            match self.process.wait(Some(timeout))? {
                WaitOutcome::Signaled | WaitOutcome::Abandoned => Ok(Some(ChildCompletion {
                    code: self.process.exit_code()?,
                    forced: false,
                })),
                WaitOutcome::TimedOut => Ok(None),
            }
        }

        pub(super) fn shutdown(
            &mut self,
            grace: Duration,
            kill_after: Duration,
        ) -> io::Result<ChildCompletion> {
            if let Some(done) = self.wait(grace)? {
                return Ok(done);
            }
            self.terminate(kill_after)
        }

        pub(super) fn terminate(&mut self, kill_after: Duration) -> io::Result<ChildCompletion> {
            if let Some(job) = self.job.as_ref() {
                let _ = job.terminate(1);
            }
            match self.process.wait(Some(kill_after))? {
                WaitOutcome::Signaled | WaitOutcome::Abandoned => {
                    self.job.take();
                    Ok(ChildCompletion {
                        code: self.process.exit_code()?,
                        forced: true,
                    })
                }
                WaitOutcome::TimedOut => Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "child process tree did not exit before kill timeout",
                )),
            }
        }

        pub(super) fn terminate_on_drop(&mut self) -> io::Result<()> {
            if let Some(job) = self.job.take() {
                let _ = job.terminate(1);
                drop(job);
            }
            let _ = self.process.wait(Some(Duration::from_secs(2)));
            Ok(())
        }
    }

    pub(super) fn suspend_process(pid: u32) -> io::Result<()> {
        open_compute_win32_ipc::suspend_process(pid)
    }

    pub(super) fn resume_process(pid: u32) -> io::Result<()> {
        open_compute_win32_ipc::resume_process(pid)
    }

    pub(super) fn process_is_dead(pid: u32) -> bool {
        const ERROR_INVALID_PARAMETER: i32 = 87;

        if pid == 0 {
            return false;
        }
        match Process::open(pid, ProcessAccess::QueryLimitedAndSynchronize) {
            Ok(proc) => matches!(
                proc.wait(Some(Duration::ZERO)),
                Ok(WaitOutcome::Signaled | WaitOutcome::Abandoned)
            ),
            // win-custody documents ERROR_INVALID_PARAMETER when the PID has left
            // the process table. Fail closed on ERROR_ACCESS_DENIED or other errors.
            Err(err) => err.raw_os_error() == Some(ERROR_INVALID_PARAMETER),
        }
    }
}

#[cfg(unix)]
mod platform {
    use super::{ChildCompletion, ChildStdio, ChildTree, SpawnSpec};
    use rustix::process::{Pid, Signal, kill_process_group};
    use std::io;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    #[derive(Debug)]
    pub(super) struct PlatformChild {
        child: Child,
        pgid: Pid,
    }

    fn resolve_stdio(stdio: ChildStdio) -> Stdio {
        match stdio {
            ChildStdio::Null => Stdio::null(),
            ChildStdio::Piped => Stdio::piped(),
            ChildStdio::File(file) => Stdio::from(file),
        }
    }

    fn completion_from_status(status: ExitStatus, forced: bool) -> ChildCompletion {
        ChildCompletion {
            code: status.code().map(|c| c as u32),
            signal: status.signal(),
            forced,
        }
    }

    pub(super) fn platform_spawn(spec: SpawnSpec) -> io::Result<ChildTree> {
        let mut command = Command::new(&spec.executable);
        command
            .args(&spec.args)
            .current_dir(&spec.current_dir)
            .env_clear()
            .envs(spec.env)
            .stdin(resolve_stdio(spec.stdin))
            .stdout(resolve_stdio(spec.stdout))
            .stderr(resolve_stdio(spec.stderr))
            .process_group(0);

        let mut child = command.spawn()?;
        let pid = child.id();
        let pgid = Pid::from_raw(i32::try_from(pid).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "child pid exceeds i32::MAX")
        })?)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "child pid is zero"))?;

        let stdin = child
            .stdin
            .take()
            .map(|pipe| std::fs::File::from(std::os::fd::OwnedFd::from(pipe)));
        let stdout = child
            .stdout
            .take()
            .map(|pipe| std::fs::File::from(std::os::fd::OwnedFd::from(pipe)));
        let stderr = child
            .stderr
            .take()
            .map(|pipe| std::fs::File::from(std::os::fd::OwnedFd::from(pipe)));

        Ok(ChildTree {
            inner: PlatformChild { child, pgid },
            pid,
            stdin,
            stdout,
            stderr,
            completion: None,
        })
    }

    impl PlatformChild {
        pub(super) fn try_wait(&mut self) -> io::Result<Option<ChildCompletion>> {
            Ok(self
                .child
                .try_wait()?
                .map(|status| completion_from_status(status, false)))
        }

        pub(super) fn wait(&mut self, timeout: Duration) -> io::Result<Option<ChildCompletion>> {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(status) = self.child.try_wait()? {
                    return Ok(Some(completion_from_status(status, false)));
                }
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Ok(None);
                };
                thread::sleep(remaining.min(Duration::from_millis(10)));
            }
        }

        pub(super) fn shutdown(
            &mut self,
            grace: Duration,
            kill_after: Duration,
        ) -> io::Result<ChildCompletion> {
            let stdin_grace = grace / 2;
            if let Some(done) = self.wait(stdin_grace)? {
                return Ok(done);
            }
            let _ = kill_process_group(self.pgid, Signal::TERM);
            if let Some(done) = self.wait(grace.saturating_sub(stdin_grace))? {
                return Ok(done);
            }
            self.terminate(kill_after)
        }

        pub(super) fn terminate(&mut self, kill_after: Duration) -> io::Result<ChildCompletion> {
            let _ = kill_process_group(self.pgid, Signal::KILL);
            let deadline = Instant::now() + kill_after;
            loop {
                if let Some(status) = self.child.try_wait()? {
                    return Ok(completion_from_status(status, true));
                }
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "child process group did not exit before kill timeout",
                    ));
                };
                thread::sleep(remaining.min(Duration::from_millis(10)));
            }
        }

        pub(super) fn terminate_on_drop(&mut self) -> io::Result<()> {
            let _ = kill_process_group(self.pgid, Signal::KILL);
            let _ = self.child.wait();
            Ok(())
        }
    }

    fn pid_from_u32(pid: u32) -> io::Result<Pid> {
        let raw = i32::try_from(pid).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "process ID exceeds i32::MAX")
        })?;
        Pid::from_raw(raw).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "process ID must be non-zero")
        })
    }

    pub(super) fn suspend_process(pid: u32) -> io::Result<()> {
        rustix::process::kill_process(pid_from_u32(pid)?, Signal::STOP).map_err(io::Error::from)
    }

    pub(super) fn resume_process(pid: u32) -> io::Result<()> {
        rustix::process::kill_process(pid_from_u32(pid)?, Signal::CONT).map_err(io::Error::from)
    }

    pub(super) fn process_is_dead(pid: u32) -> bool {
        let Ok(pid) = pid_from_u32(pid) else {
            return false;
        };
        matches!(
            rustix::process::test_kill_process(pid),
            Err(rustix::io::Errno::SRCH)
        )
    }
}

/// Suspends all threads of process `pid` on Windows or sends `SIGSTOP` on Unix.
pub fn suspend_process(pid: u32) -> io::Result<()> {
    platform::suspend_process(pid)
}

/// Resumes all threads of process `pid` on Windows or sends `SIGCONT` on Unix.
pub fn resume_process(pid: u32) -> io::Result<()> {
    platform::resume_process(pid)
}

/// Returns `true` only when the OS confirms that process `pid` has exited or no
/// longer exists; returns `false` for live processes or ambiguous errors.
pub fn process_is_dead(pid: u32) -> bool {
    platform::process_is_dead(pid)
}

use platform::{PlatformChild, platform_spawn};
