//! Isolated parser child lifecycle, resource fencing, and bounded protocol I/O.

use open_compute_core::{ErrorCode, Redactor};
use open_compute_document_parser::MAX_OUTPUT_FRAME_BYTES;
use open_compute_runtime::{HostProcessSpec, VerifiedLaunchImage, run_host_process};
use sha2::{Digest as _, Sha256};
use std::ffi::OsString;
#[cfg(all(test, unix))]
use std::fs::File;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::time::Duration;

pub(super) async fn run_parser_child(
    executable: &VerifiedLaunchImage,
    tmp_root: &Path,
    frame: Vec<u8>,
    deadline: Duration,
    max_stderr: usize,
    max_address_space_bytes: u64,
    max_cpu_seconds: u64,
) -> Result<Vec<u8>, ErrorCode> {
    let working_dir = ParserWorkingDirectory::create(tmp_root)?;
    let result = run_parser_image(
        executable,
        frame,
        deadline,
        max_stderr,
        max_address_space_bytes,
        max_cpu_seconds,
        working_dir.path(),
    )
    .await;
    crate::task_workspace::mark_completed(working_dir.path())
        .map_err(|_| ErrorCode::DocumentUnavailable)?;
    match result {
        Ok(output) => Ok(output),
        Err(failure) => {
            failure.report();
            Err(failure.error_code())
        }
    }
}

struct ParserWorkingDirectory {
    workspace: tempfile::TempDir,
}

impl ParserWorkingDirectory {
    fn create(tmp_root: &Path) -> Result<Self, ErrorCode> {
        let workspace = crate::task_workspace::create(tmp_root, "document-parser-")
            .map_err(|_| ErrorCode::DocumentUnavailable)?;
        Ok(Self { workspace })
    }

    fn path(&self) -> &Path {
        self.workspace.path()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ParserFailureKind {
    #[cfg(all(test, unix))]
    Spawn,
    InputIo,
    OutputIo,
    TimedOut,
    ProcessExited,
    StdoutLimit,
    StderrLimit,
}

impl ParserFailureKind {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            #[cfg(all(test, unix))]
            Self::Spawn => "spawn",
            Self::InputIo => "input_io",
            Self::OutputIo => "output_io",
            Self::TimedOut => "timeout",
            Self::ProcessExited => "process_exit",
            Self::StdoutLimit => "stdout_limit",
            Self::StderrLimit => "stderr_limit",
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct ParserChildFailure {
    kind: ParserFailureKind,
    exit_code: Option<i32>,
    signal: Option<i32>,
    stdout_bytes: usize,
    stderr_bytes: usize,
    stderr_sha256: Option<[u8; 32]>,
}

impl ParserChildFailure {
    fn empty(kind: ParserFailureKind) -> Self {
        Self {
            kind,
            exit_code: None,
            signal: None,
            stdout_bytes: 0,
            stderr_bytes: 0,
            stderr_sha256: None,
        }
    }

    fn observed(
        kind: ParserFailureKind,
        status: Option<&ExitStatus>,
        output: &CapturedOutput,
    ) -> Self {
        Self {
            kind,
            exit_code: status.and_then(ExitStatus::code),
            signal: status.copied().and_then(exit_status_signal),
            stdout_bytes: output.stdout.len(),
            stderr_bytes: output.stderr.len(),
            stderr_sha256: (!output.stderr.is_empty())
                .then(|| Sha256::digest(&output.stderr).into()),
        }
    }

    #[cfg(all(test, unix))]
    pub(super) const fn kind(&self) -> ParserFailureKind {
        self.kind
    }

    #[cfg(all(test, unix))]
    pub(super) const fn signal(&self) -> Option<i32> {
        self.signal
    }

    #[cfg(all(test, unix))]
    pub(super) const fn exit_code(&self) -> Option<i32> {
        self.exit_code
    }

    const fn error_code(&self) -> ErrorCode {
        match self.kind {
            ParserFailureKind::TimedOut => ErrorCode::DocumentTimeout,
            ParserFailureKind::ProcessExited
            | ParserFailureKind::StdoutLimit
            | ParserFailureKind::StderrLimit => ErrorCode::DocumentProcessFailed,
            ParserFailureKind::InputIo | ParserFailureKind::OutputIo => {
                ErrorCode::DocumentUnavailable
            }
            #[cfg(all(test, unix))]
            ParserFailureKind::Spawn => ErrorCode::DocumentUnavailable,
        }
    }

    fn report(&self) {
        let stderr_sha256 = self.stderr_sha256.map_or_default(hex::encode);
        tracing::warn!(
            failure = self.kind.as_str(),
            exit_code = ?self.exit_code,
            signal = ?self.signal,
            stdout_bytes = self.stdout_bytes,
            stderr_bytes = self.stderr_bytes,
            stderr_sha256,
            "isolated document parser child failed"
        );
    }
}

fn exit_status_signal(status: ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        ExitStatusExt::signal(&status)
    }
    #[cfg(windows)]
    {
        let _ = status;
        None
    }
}

#[derive(Debug)]
struct CapturedOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

async fn run_parser_image(
    executable: &VerifiedLaunchImage,
    frame: Vec<u8>,
    deadline: Duration,
    max_stderr: usize,
    max_address_space_bytes: u64,
    max_cpu_seconds: u64,
    working_dir: &Path,
) -> Result<Vec<u8>, ParserChildFailure> {
    let output = run_host_process(
        executable,
        HostProcessSpec {
            args: vec![
                OsString::from("__document-parser-v1"),
                OsString::from(max_address_space_bytes.to_string()),
                OsString::from(max_cpu_seconds.to_string()),
            ],
            environment: vec![
                (OsString::from("HOME"), working_dir.as_os_str().to_owned()),
                (
                    OsString::from("XDG_CACHE_HOME"),
                    working_dir.as_os_str().to_owned(),
                ),
                (
                    OsString::from("XDG_CONFIG_HOME"),
                    working_dir.as_os_str().to_owned(),
                ),
                (
                    OsString::from("XDG_DATA_HOME"),
                    working_dir.as_os_str().to_owned(),
                ),
                (OsString::from("TMPDIR"), working_dir.as_os_str().to_owned()),
                (OsString::from("TMP"), working_dir.as_os_str().to_owned()),
                (OsString::from("TEMP"), working_dir.as_os_str().to_owned()),
                (
                    OsString::from("XBERG_CACHE_DIR"),
                    working_dir.join("xberg-cache").into_os_string(),
                ),
                (
                    OsString::from("LLVM_PROFILE_FILE"),
                    OsString::from(if cfg!(windows) { "NUL" } else { "/dev/null" }),
                ),
            ],
            working_directory: working_dir.to_owned(),
            stdin: frame,
            deadline,
            max_stdout: MAX_OUTPUT_FRAME_BYTES,
            max_stderr,
            redactor: Redactor::new(),
            lease: Some(working_dir.join("child.lease")),
            #[cfg(windows)]
            limits: Some(open_compute_host::ResourceLimits {
                max_memory_bytes: (max_address_space_bytes > 0)
                    .then(|| usize::try_from(max_address_space_bytes).unwrap_or(usize::MAX)),
                max_cpu_seconds: (max_cpu_seconds > 0).then_some(max_cpu_seconds),
            }),
        },
    )
    .await
    .map_err(|_| ParserChildFailure::empty(ParserFailureKind::OutputIo))?;
    let captured = CapturedOutput {
        stdout: output.stdout,
        stderr: output.stderr,
    };
    let failure = if output.timed_out {
        Some(ParserFailureKind::TimedOut)
    } else if output.stdout_overflow {
        Some(ParserFailureKind::StdoutLimit)
    } else if output.stderr_overflow {
        Some(ParserFailureKind::StderrLimit)
    } else if output.status.is_none_or(|status| !status.success()) {
        Some(ParserFailureKind::ProcessExited)
    } else if output.stdin_error {
        Some(ParserFailureKind::InputIo)
    } else {
        None
    };
    if let Some(kind) = failure {
        return Err(ParserChildFailure::observed(
            kind,
            output.status.as_ref(),
            &captured,
        ));
    }
    Ok(captured.stdout)
}

#[cfg(all(test, unix))]
pub(super) async fn run_parser_child_inner(
    executable: &Path,
    frame: Vec<u8>,
    deadline: Duration,
    max_stderr: usize,
    max_address_space_bytes: u64,
    max_cpu_seconds: u64,
    working_dir: &Path,
) -> Result<Vec<u8>, ParserChildFailure> {
    let file =
        File::open(executable).map_err(|_| ParserChildFailure::empty(ParserFailureKind::Spawn))?;
    run_parser_image(
        &VerifiedLaunchImage::from_verified_file(file),
        frame,
        deadline,
        max_stderr,
        max_address_space_bytes,
        max_cpu_seconds,
        working_dir,
    )
    .await
}

#[cfg(all(test, unix))]
pub(super) async fn run_parser_child_path(
    executable: &Path,
    frame: Vec<u8>,
    deadline: Duration,
    max_stderr: usize,
    max_address_space_bytes: u64,
    max_cpu_seconds: u64,
) -> Result<Vec<u8>, ErrorCode> {
    let tmp_root = executable.parent().ok_or(ErrorCode::DocumentUnavailable)?;
    let working = ParserWorkingDirectory::create(tmp_root)?;
    run_parser_child_inner(
        executable,
        frame,
        deadline,
        max_stderr,
        max_address_space_bytes,
        max_cpu_seconds,
        working.path(),
    )
    .await
    .map_err(|failure| failure.error_code())
}
