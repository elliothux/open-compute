//! Windows bounded child execution inside an anonymous kill-on-close Job Object.

use super::*;
use std::io::{Read, Write};
use std::os::windows::io::OwnedHandle;
use std::os::windows::process::ExitStatusExt;
use tokio::sync::oneshot;
use win_custody::{Job, JobLimits, Launch, Process, WaitOutcome, anonymous_pipe};

pub(crate) async fn run_verified_fd(
    file: &File,
    verified_path: Option<&Path>,
    args: &[&str],
    deadline: Duration,
    max_stdout: usize,
    redactor: &Redactor,
    stdout_file: Option<File>,
) -> Result<BoundedOutput, PlatformError> {
    run_exec_hook();
    let image = exec_image_for_windows(file, verified_path, None, None, false)?;
    let args = args.iter().map(OsString::from).collect::<Vec<_>>();
    let env = windows_minimal_env();
    run_image(
        &image,
        RunImageSpec {
            args: &args,
            deadline,
            max_stdout,
            max_stderr: MAX_STDERR,
            redactor,
            stdout_file,
            working_directory: None,
            environment: &env,
            stdin_bytes: Vec::new(),
            lease: None,
            limits: None,
        },
    )
    .await
}

pub(crate) async fn run_verified_fd_with_lease(
    file: &File,
    verified_path: Option<&Path>,
    lease_path: &Path,
    args: &[&str],
    deadline: Duration,
    max_stdout: usize,
    redactor: &Redactor,
    stdout_file: Option<File>,
) -> Result<BoundedOutput, PlatformError> {
    run_exec_hook();
    let image = exec_image_for_windows(file, verified_path, Some(lease_path), None, false)?;
    let args = args.iter().map(OsString::from).collect::<Vec<_>>();
    let env = windows_minimal_env();
    run_image(
        &image,
        RunImageSpec {
            args: &args,
            deadline,
            max_stdout,
            max_stderr: MAX_STDERR,
            redactor,
            stdout_file,
            working_directory: None,
            environment: &env,
            stdin_bytes: Vec::new(),
            lease: Some(lease_path),
            limits: None,
        },
    )
    .await
}

pub(super) struct RunImageSpec<'a> {
    pub(super) args: &'a [OsString],
    pub(super) deadline: Duration,
    pub(super) max_stdout: usize,
    pub(super) max_stderr: usize,
    pub(super) redactor: &'a Redactor,
    pub(super) stdout_file: Option<File>,
    pub(super) working_directory: Option<&'a Path>,
    pub(super) environment: &'a [(OsString, OsString)],
    pub(super) stdin_bytes: Vec<u8>,
    pub(super) lease: Option<&'a Path>,
    pub(super) limits: Option<open_compute_host::ResourceLimits>,
}

struct OwnedWinChild {
    job: Option<Job>,
    process: Process,
    pid: i32,
    disarmed: bool,
}

impl OwnedWinChild {
    fn try_wait(&self) -> Result<Option<std::process::ExitStatus>, PlatformError> {
        if wait_should_fail() {
            return Err(PlatformError::new(
                ErrorCode::RuntimeInvalid,
                "failed to wait for child",
            ));
        }
        self.process
            .exit_code()
            .map(|opt| opt.map(std::process::ExitStatus::from_raw))
            .map_err(|_| PlatformError::new(ErrorCode::RuntimeInvalid, "failed to wait for child"))
    }

    fn wait_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<std::process::ExitStatus>, PlatformError> {
        if wait_should_fail() {
            return Err(PlatformError::new(
                ErrorCode::RuntimeInvalid,
                "failed to wait for child",
            ));
        }
        match self.process.wait(Some(timeout)) {
            Ok(WaitOutcome::Signaled | WaitOutcome::Abandoned) => self
                .process
                .exit_code()
                .map(|opt| opt.map(std::process::ExitStatus::from_raw))
                .map_err(|_| {
                    PlatformError::new(ErrorCode::RuntimeInvalid, "failed to wait for child")
                }),
            Ok(WaitOutcome::TimedOut) => Ok(None),
            Err(_) => Err(PlatformError::new(
                ErrorCode::RuntimeInvalid,
                "failed to wait for child",
            )),
        }
    }

    fn terminate_job(&mut self) {
        record_kill_target(self.pid);
        if let Some(job) = &self.job {
            let _ = job.terminate(1);
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for OwnedWinChild {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        if let Some(job) = self.job.take() {
            let _ = job.terminate(1);
            drop(job);
        }
        let _ = self.process.wait(Some(Duration::from_secs(2)));
    }
}

pub(super) async fn run_image(
    image: &ExecImage,
    spec: RunImageSpec<'_>,
) -> Result<BoundedOutput, PlatformError> {
    let RunImageSpec {
        args,
        deadline,
        max_stdout,
        max_stderr,
        redactor,
        stdout_file,
        working_directory,
        environment,
        stdin_bytes,
        lease,
        limits,
    } = spec;

    let mut job_limits = JobLimits::new().kill_on_close(true);
    if let Some(limits) = limits {
        if let Some(bytes) = limits.max_memory_bytes
            && bytes > 0
        {
            job_limits = job_limits.job_memory(bytes);
        }
        if let Some(seconds) = limits.max_cpu_seconds
            && seconds > 0
        {
            job_limits = job_limits.job_user_time(Duration::from_secs(seconds));
        }
    }
    let job = Job::create(&job_limits).map_err(|_| {
        PlatformError::new(ErrorCode::RuntimeInvalid, "failed to create process job")
    })?;
    let (stdin_r, stdin_w) = anonymous_pipe().map_err(|_| {
        PlatformError::new(ErrorCode::RuntimeInvalid, "failed to create stdin pipe")
    })?;
    let (stdout_r, stdout_w) = anonymous_pipe().map_err(|_| {
        PlatformError::new(ErrorCode::RuntimeInvalid, "failed to create stdout pipe")
    })?;
    let (stderr_r, stderr_w) = anonymous_pipe().map_err(|_| {
        PlatformError::new(ErrorCode::RuntimeInvalid, "failed to create stderr pipe")
    })?;

    let mut launch = Launch::new(&image.program);
    launch
        .args(args)
        .env_clear()
        .stdin(&stdin_r)
        .stdout(&stdout_w)
        .stderr(&stderr_w);
    if let Some(dir) = working_directory {
        launch.current_dir(dir);
    }
    for (k, v) in environment {
        launch.env(k, v);
    }

    let process = launch.spawn_in_job(&job).map_err(|_| {
        PlatformError::new(ErrorCode::RuntimeInvalid, "failed to spawn runtime process")
    })?;
    drop(stdin_r);
    drop(stdout_w);
    drop(stderr_w);

    let pid_u32 = process
        .pid()
        .map_err(|_| PlatformError::new(ErrorCode::RuntimeInvalid, "failed to read child pid"))?;
    let pid = i32::try_from(pid_u32)
        .map_err(|_| PlatformError::new(ErrorCode::RuntimeInvalid, "child pid exceeds i32::MAX"))?;
    let owned = OwnedWinChild {
        job: Some(job),
        process,
        pid,
        disarmed: false,
    };

    let lease_path = if let Some(path) = lease {
        crate::lease::write_lease(path, pid)?;
        Some(path.to_owned())
    } else {
        None
    };

    let cancel = Arc::new(AtomicBool::new(false));
    let (done_tx, done_rx) = oneshot::channel();
    let started = std::time::Instant::now();
    let deadline_at = started.checked_add(deadline).ok_or_else(|| {
        PlatformError::new(ErrorCode::RuntimeInvalid, "process deadline overflow")
    })?;
    let hard_deadline = deadline_at.checked_add(KILL_GRACE).unwrap_or(deadline_at);

    if owner_spawn_should_fail() {
        drop(owned);
        return Err(PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "failed to start process owner thread",
        ));
    }
    let owner_cancel = cancel.clone();
    let Ok(owner) = std::thread::Builder::new()
        .name("oc-win-owner".into())
        .spawn(move || {
            let output = owner_wait(
                owned,
                stdout_r,
                stderr_r,
                stdin_w,
                stdin_bytes,
                stdout_file,
                max_stdout,
                max_stderr,
                owner_cancel,
                deadline_at,
                hard_deadline,
            );
            let output = match lease_path {
                Some(path) => crate::lease::clear_lease(&path).and(output),
                None => output,
            };
            run_owner_reaped_hook();
            let _ = done_tx.send(output);
        })
    else {
        return Err(PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "failed to start process owner thread",
        ));
    };

    let mut guard = ProcessGuard {
        cancel: Some(cancel),
        owner: Some(owner),
    };
    let result = done_rx.await.map_err(|_| {
        PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "runtime process owner task ended without a result",
        )
    })?;
    guard.disarm();
    match result {
        Ok(mut output) => {
            output.stderr = redactor.redact_bytes(output.stderr.as_slice());
            Ok(output)
        }
        Err(err) => Err(err),
    }
}

struct PipeState {
    done: Arc<AtomicBool>,
    error: Arc<Mutex<Option<PlatformError>>>,
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl PipeState {
    fn new() -> Self {
        Self {
            done: Arc::new(AtomicBool::new(false)),
            error: Arc::new(Mutex::new(None)),
            bytes: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn take_error(&self) -> Option<PlatformError> {
        self.error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    fn take_bytes(&self) -> Vec<u8> {
        std::mem::take(
            &mut *self
                .bytes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

struct ReaderDoneGuard {
    done: Arc<AtomicBool>,
}

impl Drop for ReaderDoneGuard {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
    }
}

fn owner_wait(
    mut owned: OwnedWinChild,
    stdout: OwnedHandle,
    stderr: OwnedHandle,
    stdin: OwnedHandle,
    stdin_bytes: Vec<u8>,
    mut stdout_file: Option<File>,
    max_stdout: usize,
    max_stderr: usize,
    cancel: Arc<AtomicBool>,
    deadline_at: std::time::Instant,
    hard_deadline: std::time::Instant,
) -> Result<BoundedOutput, PlatformError> {
    let pid = owned.pid;
    let overflow = Arc::new(AtomicBool::new(false));
    let stderr_overflow = Arc::new(AtomicBool::new(false));
    let stdin_error = Arc::new(AtomicBool::new(false));
    let stdout_state = PipeState::new();
    let stderr_state = PipeState::new();
    let stream_to_file = stdout_file.is_some();

    let stdout_thread = {
        let overflow = overflow.clone();
        let state = stdout_state.done.clone();
        let error = stdout_state.error.clone();
        let bytes = stdout_state.bytes.clone();
        let file = stdout_file.take();
        std::thread::spawn(move || {
            let _done = ReaderDoneGuard { done: state };
            reader_panic_hook();
            match read_stdout(File::from(stdout), file, max_stdout, &overflow) {
                Ok(out) => {
                    *bytes
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = out;
                }
                Err(err) => {
                    *error
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(err);
                }
            }
        })
    };
    let stderr_thread = {
        let overflow = stderr_overflow.clone();
        let state = stderr_state.done.clone();
        let error = stderr_state.error.clone();
        let bytes = stderr_state.bytes.clone();
        std::thread::spawn(move || {
            let _done = ReaderDoneGuard { done: state };
            match read_stderr(File::from(stderr), max_stderr, &overflow) {
                Ok(out) => {
                    *bytes
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = out;
                }
                Err(err) => {
                    *error
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(err);
                }
            }
        })
    };
    let input_done = Arc::new(AtomicBool::new(false));
    let input_thread = {
        let done = input_done.clone();
        let error = stdin_error.clone();
        std::thread::spawn(move || {
            let _done = ReaderDoneGuard { done };
            let mut pipe = File::from(stdin);
            if !stdin_bytes.is_empty() && pipe.write_all(&stdin_bytes).is_err() {
                error.store(true, Ordering::SeqCst);
            }
        })
    };

    let mut status = None;
    let mut timed_out = false;
    let mut terminated = false;
    let mut outcome_err = None;

    loop {
        let now = std::time::Instant::now();
        match owned.try_wait() {
            Ok(Some(s)) => status = Some(s),
            Ok(None) => {}
            Err(err) => {
                if outcome_err.is_none() {
                    outcome_err = Some(err);
                }
            }
        }
        if let Some(err) = stdout_state.take_error() {
            outcome_err = Some(err);
        }
        if outcome_err.is_none()
            && let Some(err) = stderr_state.take_error()
        {
            outcome_err = Some(err);
        }
        let cancelled = cancel.load(Ordering::SeqCst);
        let deadline_hit = now >= deadline_at;
        let stop_live = overflow.load(Ordering::SeqCst)
            || stderr_overflow.load(Ordering::SeqCst)
            || cancelled
            || deadline_hit
            || outcome_err.is_some();
        let readers_done = stdout_state.done.load(Ordering::SeqCst)
            && stderr_state.done.load(Ordering::SeqCst)
            && input_done.load(Ordering::SeqCst);
        if status.is_some() && readers_done {
            break;
        }
        if stop_live && !terminated {
            owned.terminate_job();
            terminated = true;
            timed_out = cancelled || deadline_hit;
        }
        if terminated && status.is_none() {
            if let Ok(Some(s)) = owned.wait_timeout(Duration::from_millis(20)) {
                status = Some(s);
            }
            if now >= hard_deadline {
                break;
            }
            continue;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    if terminated && let Some(job) = owned.job.take() {
        let _ = job.terminate(1);
    }
    if status.is_none()
        && let Ok(Some(s)) = owned.wait_timeout(Duration::from_secs(2))
    {
        status = Some(s);
    }

    let mut panicked = false;
    panicked |= stdout_thread.join().is_err();
    panicked |= stderr_thread.join().is_err();
    panicked |= input_thread.join().is_err();
    if panicked && outcome_err.is_none() {
        outcome_err = Some(PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "runtime output reader panicked",
        ));
    }
    if let Some(err) = stdout_state
        .take_error()
        .or_else(|| stderr_state.take_error())
        && outcome_err.is_none()
    {
        outcome_err = Some(err);
    }
    let stdout_bytes = stdout_state.take_bytes();
    let stderr_bytes = stderr_state.take_bytes();
    if let Some(err) = outcome_err {
        return Err(err);
    }
    owned.disarm();
    Ok(BoundedOutput {
        status,
        stdout: if stream_to_file {
            Vec::new()
        } else {
            stdout_bytes
        },
        stderr: stderr_bytes,
        timed_out,
        stdout_overflow: overflow.load(Ordering::SeqCst),
        stderr_overflow: stderr_overflow.load(Ordering::SeqCst),
        stdin_error: stdin_error.load(Ordering::SeqCst),
        pid: Some(pid),
    })
}

fn read_stdout(
    mut pipe: File,
    mut file: Option<File>,
    max_stdout: usize,
    overflow: &AtomicBool,
) -> Result<Vec<u8>, PlatformError> {
    let mut mem = Vec::new();
    let mut written = 0usize;
    let mut tmp = [0u8; 8192];
    loop {
        if stdout_read_should_fail() {
            return Err(PlatformError::new(
                ErrorCode::RuntimeInvalid,
                "failed to read runtime stdout",
            ));
        }
        match pipe.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                if written.saturating_add(n) > max_stdout {
                    overflow.store(true, Ordering::SeqCst);
                    let mut drain = [0u8; 8192];
                    while let Ok(k) = pipe.read(&mut drain) {
                        if k == 0 {
                            break;
                        }
                    }
                    break;
                }
                if let Some(out) = file.as_mut() {
                    if stdout_write_should_fail() || out.write_all(&tmp[..n]).is_err() {
                        return Err(PlatformError::new(
                            ErrorCode::ConfigCompileFailed,
                            "failed to write compile output",
                        ));
                    }
                } else {
                    mem.extend_from_slice(&tmp[..n]);
                }
                written += n;
            }
            Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => break,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => {
                return Err(PlatformError::new(
                    ErrorCode::RuntimeInvalid,
                    "failed to read runtime stdout",
                ));
            }
        }
    }
    if let Some(out) = file.as_mut()
        && !overflow.load(Ordering::SeqCst)
    {
        if stdout_flush_should_fail() || out.flush().is_err() {
            return Err(PlatformError::new(
                ErrorCode::ConfigCompileFailed,
                "failed to flush compile output",
            ));
        }
        if stdout_sync_should_fail() || out.sync_all().is_err() {
            return Err(PlatformError::new(
                ErrorCode::ConfigCompileFailed,
                "failed to fsync compile output",
            ));
        }
    }
    Ok(mem)
}

fn read_stderr(
    mut pipe: File,
    max_stderr: usize,
    overflow: &AtomicBool,
) -> Result<Vec<u8>, PlatformError> {
    let mut err = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        if stderr_read_should_fail() {
            return Err(PlatformError::new(
                ErrorCode::RuntimeInvalid,
                "failed to read runtime stderr",
            ));
        }
        match pipe.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                let previous = err.len();
                if err.len() < max_stderr {
                    let take = (max_stderr - err.len()).min(n);
                    err.extend_from_slice(&tmp[..take]);
                }
                if previous.saturating_add(n) > max_stderr {
                    overflow.store(true, Ordering::SeqCst);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => break,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => {
                return Err(PlatformError::new(
                    ErrorCode::RuntimeInvalid,
                    "failed to read runtime stderr",
                ));
            }
        }
    }
    Ok(err)
}

pub(crate) struct ProcessGuard {
    pub(crate) cancel: Option<Arc<AtomicBool>>,
    pub(crate) owner: Option<std::thread::JoinHandle<()>>,
}

impl ProcessGuard {
    pub(crate) fn disarm(&mut self) {
        self.cancel.take();
        let _ = self.owner.take();
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        let Some(cancel) = self.cancel.take() else {
            return;
        };
        cancel.store(true, Ordering::SeqCst);
        let _ = self.owner.take();
    }
}
