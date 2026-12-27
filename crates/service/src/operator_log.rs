//! Unified cross-platform operator logger contract.
//!
//! Operator logs record daemon, service, and instance lifecycle events only.
//! Tenant request/response payloads and Worker console logs belong to the
//! separate `[observability]` authority and must never be written here.
//!
//! Every emitted event is buffered up to a strict per-event byte cap, scrubbed
//! through a shared [`Redactor`] before hitting any output sink, and optionally
//! persisted to an owner-private (`0600` on Unix, private ACL on Windows)
//! atomically rotated `ocd.log`.

use crate::config_load::InstanceEnv;
use open_compute_core::config::MAX_LOG_ROTATED_FILES;
use open_compute_core::{
    ErrorCode, LogFormat, LogLevel, LoggingConfig, PlatformError, Redactor, SecretBytes,
    SecretString,
};
#[cfg(unix)]
use rustix::fs::{Mode, OFlags};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, IsTerminal, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
use tracing::Subscriber;
use tracing::metadata::LevelFilter;
use tracing_subscriber::fmt::MakeWriter;
use zeroize::Zeroize;

/// Canonical operator daemon log filename inside each OCD scope root.
pub const OPERATOR_LOG_FILE_NAME: &str = "ocd.log";
const MAX_LOG_EVENT_BYTES: usize = 64 * 1024;
const MAX_RAW_LOG_EVENT_BYTES: usize = 1024 * 1024;
const TRUNCATED_SUFFIX: &[u8] = b"...[TRUNCATED]\n";
const JSON_FALLBACK_EVENT: &[u8] =
    br#"{"level":"WARN","fields":{"message":"operator log event truncated after redaction","truncated":true}}"#;

static GLOBAL_REDACTOR: OnceLock<Arc<RwLock<Redactor>>> = OnceLock::new();
static ROTATE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Return the process-wide operator log redactor.
#[must_use]
pub(crate) fn global_redactor() -> Arc<RwLock<Redactor>> {
    Arc::clone(GLOBAL_REDACTOR.get_or_init(|| Arc::new(RwLock::new(Redactor::new()))))
}

/// Register a secret UTF-8 value with the process-wide operator log redactor.
pub fn register_secret(secret: &SecretString) {
    let redactor = global_redactor();
    let mut guard = redactor.write().unwrap_or_else(PoisonError::into_inner);
    guard.register_secret_string(secret);
}

/// Register raw secret bytes with the process-wide operator log redactor.
pub fn register_secret_bytes(secret: &SecretBytes) {
    let redactor = global_redactor();
    let mut guard = redactor.write().unwrap_or_else(PoisonError::into_inner);
    guard.register_secret_bytes(secret);
}

/// Register every loaded secret value from an explicit [`InstanceEnv`] with the
/// process-wide operator log redactor.
pub fn register_instance_env(env: &InstanceEnv) {
    if env.is_empty() {
        return;
    }
    let redactor = global_redactor();
    let mut guard = redactor.write().unwrap_or_else(PoisonError::into_inner);
    env.register_with_redactor(&mut guard);
}

/// Compute the rotated backup path for `active` at 1-based rotation `index`
/// (for example `ocd.log` -> `ocd.log.1`).
#[must_use]
pub fn rotated_log_path(active: &Path, index: u32) -> PathBuf {
    let mut name = active
        .file_name()
        .map_or_else(|| OsString::from(OPERATOR_LOG_FILE_NAME), OsString::from);
    name.push(format!(".{index}"));
    match active.parent() {
        Some(parent) => parent.join(name),
        None => PathBuf::from(name),
    }
}

/// Initialize the global `tracing` subscriber using the unified operator logger contract.
///
/// When `log_path` is provided and openable without following links, operator events are
/// scrubbed and written to the bounded rotating `ocd.log` (and mirrored to `stderr` unless
/// `stderr` already targets the exact same file). If `log_path` cannot be opened, logging
/// falls back safely to scrubbed `stderr` output.
pub fn init_operator_logging(config: &LoggingConfig, log_path: Option<&Path>) {
    let redactor = global_redactor();
    let subscriber = match build_operator_subscriber(config, log_path, true, Arc::clone(&redactor))
    {
        Ok(subscriber) => subscriber,
        Err(_) => match build_operator_subscriber(config, None, true, redactor) {
            Ok(subscriber) => subscriber,
            Err(_) => return,
        },
    };
    let _ = tracing::subscriber::set_global_default(subscriber);
}

/// Build an operator `tracing` subscriber backed by an explicit [`Redactor`] and
/// optional bounded rotating log file.
pub fn build_operator_subscriber(
    config: &LoggingConfig,
    log_path: Option<&Path>,
    emit_stderr: bool,
    redactor: Arc<RwLock<Redactor>>,
) -> Result<Box<dyn Subscriber + Send + Sync>, PlatformError> {
    config.validate()?;
    let rotating = match log_path {
        Some(path) => Some(Arc::new(RotatingLogFile::open(
            path.to_path_buf(),
            config.max_file_bytes,
            config.max_rotated_files,
        )?)),
        None => None,
    };
    let mirror_stderr = if let Some(path) = log_path {
        emit_stderr && !stderr_matches_path(path)
    } else {
        emit_stderr
    };
    let make_writer = OperatorLogMakeWriter {
        redactor: Arc::clone(&redactor),
        file: rotating,
        emit_stderr: mirror_stderr,
        format: config.format,
    };
    let level = level_filter(config.level);
    let subscriber: Box<dyn Subscriber + Send + Sync> = match config.format {
        LogFormat::Json => Box::new(
            tracing_subscriber::fmt()
                .json()
                .with_max_level(level)
                .with_writer(make_writer)
                .with_ansi(false)
                .with_current_span(false)
                .with_span_list(false)
                .finish(),
        ),
        LogFormat::Text => Box::new(
            tracing_subscriber::fmt()
                .compact()
                .with_max_level(level)
                .fmt_fields(RedactingCompactFields {
                    redactor: Arc::clone(&redactor),
                })
                .with_writer(make_writer)
                .with_ansi(mirror_stderr && log_path.is_none() && io::stderr().is_terminal())
                .finish(),
        ),
    };
    Ok(subscriber)
}

/// Read up to `max_lines` trailing lines from a bounded `max_bytes` window at the end
/// of an operator log file without following symlinks.
pub fn read_recent_log_lines(
    path: &Path,
    max_lines: usize,
    max_bytes: u64,
) -> Result<String, PlatformError> {
    let unreadable = || {
        PlatformError::new(
            ErrorCode::PlatformUnavailable,
            "failed to read the daemon log",
        )
    };
    let mut file = match open_compute_host::open_regular_nofollow(path, false, false, false) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(_) => return Err(unreadable()),
    };
    let meta = file.metadata().map_err(|_| unreadable())?;
    if !meta.file_type().is_file() {
        return Err(unreadable());
    }
    let size = meta.len();
    let start = size.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start))
        .map_err(|_| unreadable())?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| unreadable())?;
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().skip(usize::from(start > 0)).collect();
    let mut tail = lines[lines.len().saturating_sub(max_lines)..].join("\n");
    if !tail.is_empty() {
        tail.push('\n');
    }
    Ok(tail)
}

const fn level_filter(level: LogLevel) -> LevelFilter {
    match level {
        LogLevel::Error => LevelFilter::ERROR,
        LogLevel::Warn => LevelFilter::WARN,
        LogLevel::Info => LevelFilter::INFO,
        LogLevel::Debug => LevelFilter::DEBUG,
        LogLevel::Trace => LevelFilter::TRACE,
    }
}

#[derive(Debug)]
struct RotatingFileState {
    file: Option<File>,
    current_len: u64,
}

/// Owner-private, atomically rotating operator log file sink.
#[derive(Debug)]
pub struct RotatingLogFile {
    path: PathBuf,
    max_file_bytes: u64,
    max_rotated_files: u32,
    state: Mutex<RotatingFileState>,
}

impl RotatingLogFile {
    /// Open or create the active owner-private log file without following symlinks.
    pub fn open(
        path: PathBuf,
        max_file_bytes: u64,
        max_rotated_files: u32,
    ) -> Result<Self, PlatformError> {
        if !path.is_absolute() || path.file_name().is_none() || path.parent().is_none() {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "operator log path must be an absolute file path",
            ));
        }
        let check = LoggingConfig {
            max_file_bytes,
            max_rotated_files,
            ..LoggingConfig::default()
        };
        check.validate()?;
        let file = open_private_log_file(&path).map_err(|_| {
            PlatformError::new(
                ErrorCode::PlatformUnavailable,
                "failed to open owner-private operator log file",
            )
        })?;
        let current_len = file
            .metadata()
            .map_err(|_| {
                PlatformError::new(
                    ErrorCode::PlatformUnavailable,
                    "failed to inspect operator log file",
                )
            })?
            .len();
        Ok(Self {
            path,
            max_file_bytes,
            max_rotated_files,
            state: Mutex::new(RotatingFileState {
                file: Some(file),
                current_len,
            }),
        })
    }

    /// Write one already-redacted log event, atomically rotating beforehand when the
    /// active file would exceed `max_file_bytes`.
    pub fn write_event(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.file.is_none() {
            let file = open_private_log_file(&self.path)?;
            state.current_len = file.metadata()?.len();
            state.file = Some(file);
        }
        let incoming = bytes.len() as u64;
        if state.current_len > 0 && state.current_len.saturating_add(incoming) > self.max_file_bytes
        {
            self.rotate_locked(&mut state)?;
        }
        let Some(file) = state.file.as_mut() else {
            return Err(io::Error::other("operator log handle is unavailable"));
        };
        file.write_all(bytes)?;
        file.flush()?;
        state.current_len = state.current_len.saturating_add(incoming);
        Ok(())
    }

    fn rotate_locked(&self, state: &mut RotatingFileState) -> io::Result<()> {
        if let Some(mut file) = state.file.take() {
            let _ = file.flush();
        }
        let Some(parent) = self.path.parent() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "operator log parent directory is missing",
            ));
        };
        if self.max_rotated_files == 0 {
            let temp_path = self.temp_rotation_path(parent);
            let _temp_file = create_new_private_file(&temp_path)?;
            drop(_temp_file);
            if let Err(err) = open_compute_host::atomic_replace_file(&temp_path, &self.path) {
                let _ = fs::remove_file(&temp_path);
                return Err(err);
            }
            cleanup_excess_backups(&self.path, 0);
        } else {
            cleanup_excess_backups(&self.path, self.max_rotated_files);
            let oldest = rotated_log_path(&self.path, self.max_rotated_files);
            remove_if_exists(&oldest)?;
            for index in (1..self.max_rotated_files).rev() {
                let src = rotated_log_path(&self.path, index);
                if fs::symlink_metadata(&src).is_ok() {
                    let dst = rotated_log_path(&self.path, index + 1);
                    open_compute_host::atomic_replace_file(&src, &dst)?;
                }
            }
            if fs::symlink_metadata(&self.path).is_ok() {
                let first_backup = rotated_log_path(&self.path, 1);
                open_compute_host::atomic_replace_file(&self.path, &first_backup)?;
                let _ = enforce_private_permissions(&first_backup);
            }
        }
        let fresh = open_private_log_file(&self.path)?;
        let _ = open_compute_host::sync_dir(parent);
        state.current_len = fresh.metadata()?.len();
        state.file = Some(fresh);
        Ok(())
    }

    fn temp_rotation_path(&self, parent: &Path) -> PathBuf {
        let seq = ROTATE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let mut name = self
            .path
            .file_name()
            .map_or_else(|| OsString::from(OPERATOR_LOG_FILE_NAME), OsString::from);
        name.push(format!(".rotate.{pid}.{seq}.tmp"));
        parent.join(name)
    }
}

fn cleanup_excess_backups(active: &Path, keep: u32) {
    for index in (keep.saturating_add(1))..=MAX_LOG_ROTATED_FILES {
        let candidate = rotated_log_path(active, index);
        let _ = remove_if_exists(&candidate);
    }
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
fn open_private_log_file(path: &Path) -> io::Result<File> {
    let fd = rustix::fs::open(
        path,
        OFlags::WRONLY | OFlags::CREATE | OFlags::APPEND | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(io::Error::from)?;
    let file = File::from(fd);
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "operator log path must be a regular file",
        ));
    }
    rustix::fs::fchmod(&file, Mode::from_bits_truncate(0o600)).map_err(io::Error::from)?;
    Ok(file)
}

#[cfg(windows)]
fn open_private_log_file(path: &Path) -> io::Result<File> {
    let mut file = open_compute_host::open_regular_nofollow(path, true, true, false)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "operator log path must be a regular file",
        ));
    }
    open_compute_host::set_private_file_permissions(path)?;
    file.seek(SeekFrom::End(0))?;
    Ok(file)
}

#[cfg(unix)]
fn create_new_private_file(path: &Path) -> io::Result<File> {
    let fd = rustix::fs::open(
        path,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(io::Error::from)?;
    let file = File::from(fd);
    rustix::fs::fchmod(&file, Mode::from_bits_truncate(0o600)).map_err(io::Error::from)?;
    Ok(file)
}

#[cfg(windows)]
fn create_new_private_file(path: &Path) -> io::Result<File> {
    let file = open_compute_host::open_regular_nofollow(path, true, true, true)?;
    open_compute_host::set_private_file_permissions(path)?;
    Ok(file)
}

fn enforce_private_permissions(path: &Path) -> io::Result<()> {
    open_compute_host::set_private_file_permissions(path)
}

#[cfg(unix)]
fn stderr_matches_path(path: &Path) -> bool {
    let Ok(stderr_stat) = rustix::fs::fstat(io::stderr()) else {
        return false;
    };
    let Ok(file) = open_compute_host::open_regular_nofollow(path, false, false, false) else {
        return false;
    };
    let Ok(file_stat) = rustix::fs::fstat(&file) else {
        return false;
    };
    stderr_stat.st_dev == file_stat.st_dev && stderr_stat.st_ino == file_stat.st_ino
}

#[cfg(windows)]
fn stderr_matches_path(_path: &Path) -> bool {
    false
}

struct RedactingCompactFields {
    redactor: Arc<RwLock<Redactor>>,
}

impl<'writer> tracing_subscriber::fmt::FormatFields<'writer> for RedactingCompactFields {
    fn format_fields<R: tracing_subscriber::field::RecordFields>(
        &self,
        writer: tracing_subscriber::fmt::format::Writer<'writer>,
        fields: R,
    ) -> std::fmt::Result {
        let mut visitor = RedactingFieldVisitor {
            writer,
            redactor: &self.redactor,
            wrote_any: false,
            result: Ok(()),
        };
        fields.record(&mut visitor);
        visitor.result
    }
}

struct RedactingFieldVisitor<'a, 'writer> {
    writer: tracing_subscriber::fmt::format::Writer<'writer>,
    redactor: &'a Arc<RwLock<Redactor>>,
    wrote_any: bool,
    result: std::fmt::Result,
}

impl RedactingFieldVisitor<'_, '_> {
    fn write_entry(&mut self, field: &tracing::field::Field, value: &str, quote: bool) {
        if self.result.is_err() {
            return;
        }
        let guard = self.redactor.read().unwrap_or_else(PoisonError::into_inner);
        let safe_value = guard.redact(value);
        let safe_name = if field.name() == "message" {
            None
        } else {
            Some(guard.redact(field.name()))
        };
        drop(guard);
        if self.wrote_any {
            self.result = std::fmt::Write::write_char(&mut self.writer, ' ');
            if self.result.is_err() {
                return;
            }
        }
        self.wrote_any = true;
        self.result = match safe_name {
            None => std::fmt::Write::write_str(&mut self.writer, &safe_value),
            Some(name) if quote => write!(self.writer, "{name}={safe_value:?}"),
            Some(name) => write!(self.writer, "{name}={safe_value}"),
        };
    }
}

impl tracing::field::Visit for RedactingFieldVisitor<'_, '_> {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.write_entry(field, value, field.name() != "message");
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let mut raw = format!("{value:?}");
        self.write_entry(field, &raw, false);
        raw.zeroize();
    }
}

/// `tracing_subscriber` `MakeWriter` that buffers one event, scrubs registered secrets
/// via [`Redactor`], zeroizes the raw buffer, and writes atomically to `ocd.log` and/or `stderr`.
#[derive(Clone)]
pub struct OperatorLogMakeWriter {
    redactor: Arc<RwLock<Redactor>>,
    file: Option<Arc<RotatingLogFile>>,
    emit_stderr: bool,
    format: LogFormat,
}

impl<'a> MakeWriter<'a> for OperatorLogMakeWriter {
    type Writer = OperatorLogEventWriter;

    fn make_writer(&'a self) -> Self::Writer {
        OperatorLogEventWriter {
            redactor: Arc::clone(&self.redactor),
            file: self.file.clone(),
            emit_stderr: self.emit_stderr,
            format: self.format,
            buffer: Vec::with_capacity(256),
            overflowed: false,
        }
    }
}

/// Per-event scrubbing writer returned by [`OperatorLogMakeWriter`].
pub struct OperatorLogEventWriter {
    redactor: Arc<RwLock<Redactor>>,
    file: Option<Arc<RotatingLogFile>>,
    emit_stderr: bool,
    format: LogFormat,
    buffer: Vec<u8>,
    overflowed: bool,
}

impl OperatorLogEventWriter {
    fn commit(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() && !self.overflowed {
            return Ok(());
        }
        let redacted = {
            let guard = self.redactor.read().unwrap_or_else(PoisonError::into_inner);
            sanitize_operator_event(self.format, &self.buffer, self.overflowed, &guard)
        };
        self.buffer.zeroize();
        self.buffer.clear();
        self.overflowed = false;

        let file_result = match &self.file {
            Some(file) => file.write_event(&redacted),
            None => Ok(()),
        };
        if self.emit_stderr {
            let mut stderr = io::stderr().lock();
            let _ = stderr.write_all(&redacted);
        }
        file_result
    }
}

impl Write for OperatorLogEventWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if !self.overflowed {
            let remaining = MAX_RAW_LOG_EVENT_BYTES.saturating_sub(self.buffer.len());
            if buf.len() <= remaining {
                self.buffer.extend_from_slice(buf);
            } else {
                // Never emit a partially buffered raw prefix when the safety cap trips.
                self.buffer.zeroize();
                self.buffer.clear();
                self.overflowed = true;
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.commit()
    }
}

impl Drop for OperatorLogEventWriter {
    fn drop(&mut self) {
        let _ = self.commit();
        self.buffer.zeroize();
    }
}

fn sanitize_operator_event(
    format: LogFormat,
    raw: &[u8],
    overflowed: bool,
    redactor: &Redactor,
) -> Vec<u8> {
    match format {
        LogFormat::Json => {
            if overflowed {
                return json_fallback_line();
            }
            let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(raw) else {
                return json_fallback_line();
            };
            redact_json_strings(&mut value, redactor);
            let Ok(mut encoded) = serde_json::to_vec(&value) else {
                return json_fallback_line();
            };
            encoded.push(b'\n');
            if encoded.len() > MAX_LOG_EVENT_BYTES {
                return json_fallback_line();
            }
            encoded
        }
        LogFormat::Text => {
            if overflowed {
                return b"[OPERATOR_LOG_EVENT_TRUNCATED]\n".to_vec();
            }
            let mut redacted = redactor.redact_bytes(raw);
            if redacted.len() > MAX_LOG_EVENT_BYTES {
                let mut end = MAX_LOG_EVENT_BYTES.saturating_sub(TRUNCATED_SUFFIX.len());
                while end > 0 && (redacted[end] & 0b1100_0000) == 0b1000_0000 {
                    end -= 1;
                }
                redacted.truncate(end);
                redacted.extend_from_slice(TRUNCATED_SUFFIX);
            }
            redacted
        }
    }
}

fn json_fallback_line() -> Vec<u8> {
    let mut out = Vec::with_capacity(JSON_FALLBACK_EVENT.len() + 1);
    out.extend_from_slice(JSON_FALLBACK_EVENT);
    out.push(b'\n');
    out
}

fn redact_json_strings(value: &mut serde_json::Value, redactor: &Redactor) {
    match value {
        serde_json::Value::String(text) => {
            let mut original = std::mem::take(text);
            *text = redactor.redact(&original);
            original.zeroize();
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_json_strings(item, redactor);
            }
        }
        serde_json::Value::Object(map) => {
            let keys: Vec<String> = map.keys().cloned().collect();
            for key in keys {
                if let Some(mut entry) = map.remove(&key) {
                    redact_json_strings(&mut entry, redactor);
                    let safe_key = redactor.redact(&key);
                    map.insert(safe_key, entry);
                }
            }
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use open_compute_core::{LogFormat, LogLevel, LoggingConfig};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn operator_logger_scrubs_secrets_respects_level_and_formats() {
        let dir = tempfile::tempdir().unwrap();
        let json_log = dir.path().join("ocd.log");
        let redactor = Arc::new(RwLock::new(Redactor::new()));
        redactor
            .write()
            .unwrap()
            .register_secret_string(&SecretString::new("super-secret-env-token-987654"));

        let config = LoggingConfig {
            level: LogLevel::Warn,
            format: LogFormat::Json,
            max_file_bytes: 64 * 1024,
            max_rotated_files: 2,
        };
        let subscriber =
            build_operator_subscriber(&config, Some(&json_log), false, Arc::clone(&redactor))
                .unwrap();
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("info event filtered out by warn level");
            tracing::warn!(
                token = "super-secret-env-token-987654",
                "operator warning with leaked token super-secret-env-token-987654"
            );
        });

        let contents = fs::read_to_string(&json_log).unwrap();
        assert!(!contents.contains("info event filtered out"));
        assert!(!contents.contains("super-secret-env-token-987654"));
        assert!(contents.contains("[REDACTED]"));
        let parsed: serde_json::Value = serde_json::from_str(contents.trim()).unwrap();
        assert_eq!(parsed["level"], "WARN");

        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&json_log).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let text_log = dir.path().join("text.log");
        let text_config = LoggingConfig {
            level: LogLevel::Info,
            format: LogFormat::Text,
            max_file_bytes: 64 * 1024,
            max_rotated_files: 2,
        };
        let text_subscriber =
            build_operator_subscriber(&text_config, Some(&text_log), false, redactor).unwrap();
        let escaped_secret = "tok\"with\\slash\nandline";
        let escaped_redactor = Arc::new(RwLock::new(Redactor::new()));
        escaped_redactor
            .write()
            .unwrap()
            .register_str(escaped_secret);
        let escaped_text_log = dir.path().join("text-escaped.log");
        let escaped_subscriber = build_operator_subscriber(
            &text_config,
            Some(&escaped_text_log),
            false,
            escaped_redactor,
        )
        .unwrap();
        tracing::subscriber::with_default(text_subscriber, || {
            tracing::info!("plain text lifecycle event super-secret-env-token-987654");
        });
        tracing::subscriber::with_default(escaped_subscriber, || {
            tracing::info!(credential = escaped_secret, "escaped structured field");
        });
        let text_contents = fs::read_to_string(&text_log).unwrap();
        assert!(text_contents.contains("plain text lifecycle event [REDACTED]"));
        assert!(!text_contents.contains("super-secret-env-token-987654"));
        let escaped_contents = fs::read_to_string(&escaped_text_log).unwrap();
        assert!(escaped_contents.contains("[REDACTED]"));
        assert!(!escaped_contents.contains("tok"));
        assert!(!escaped_contents.contains("andline"));
    }

    #[test]
    fn operator_logger_rotates_atomically_with_0600_and_bounded_backups() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("ocd.log");
        let redactor = Arc::new(RwLock::new(Redactor::new()));
        let config = LoggingConfig {
            level: LogLevel::Info,
            format: LogFormat::Json,
            max_file_bytes: 1024,
            max_rotated_files: 2,
        };
        let subscriber =
            build_operator_subscriber(&config, Some(&log_path), false, redactor).unwrap();
        tracing::subscriber::with_default(subscriber, || {
            for seq in 0..40_u32 {
                tracing::info!(
                    seq,
                    payload = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                    "operator lifecycle rotation event"
                );
            }
        });

        let backup1 = rotated_log_path(&log_path, 1);
        let backup2 = rotated_log_path(&log_path, 2);
        let backup3 = rotated_log_path(&log_path, 3);
        assert!(log_path.is_file(), "active ocd.log must exist");
        assert!(backup1.is_file(), "ocd.log.1 must exist after rotation");
        assert!(backup2.is_file(), "ocd.log.2 must exist after rotation");
        assert!(
            !backup3.exists(),
            "ocd.log.3 must not exist when max_rotated_files == 2"
        );

        for file in [&log_path, &backup1, &backup2] {
            let meta = fs::metadata(file).unwrap();
            assert!(
                meta.len() <= 1024,
                "{} exceeded max_file_bytes: {}",
                file.display(),
                meta.len()
            );
            #[cfg(unix)]
            assert_eq!(
                meta.permissions().mode() & 0o777,
                0o600,
                "{} must keep mode 0600",
                file.display()
            );
            // Every line in every rotated file must remain complete valid JSON (no mid-line splits).
            for line in fs::read_to_string(file).unwrap().lines() {
                let value: serde_json::Value = serde_json::from_str(line).unwrap();
                assert_eq!(value["level"], "INFO");
            }
        }
        // Latest event must be present in active ocd.log via read_recent_log_lines.
        let recent = read_recent_log_lines(&log_path, 100, 1024 * 1024).unwrap();
        assert!(recent.contains("\"seq\":39"));
    }

    #[test]
    fn operator_logger_zero_backups_replaces_active_log_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("ocd.log");
        let redactor = Arc::new(RwLock::new(Redactor::new()));
        let config = LoggingConfig {
            level: LogLevel::Info,
            format: LogFormat::Json,
            max_file_bytes: 1024,
            max_rotated_files: 0,
        };
        let subscriber =
            build_operator_subscriber(&config, Some(&log_path), false, redactor).unwrap();
        tracing::subscriber::with_default(subscriber, || {
            for seq in 0..25_u32 {
                tracing::info!(
                    seq,
                    payload = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                    "operator lifecycle zero-backup rotation"
                );
            }
        });
        assert!(log_path.is_file());
        assert!(!rotated_log_path(&log_path, 1).exists());
        assert!(fs::metadata(&log_path).unwrap().len() <= 1024);
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&log_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn operator_logger_rejects_symlink_log_path() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.log");
        fs::write(&target, "existing\n").unwrap();
        let link = dir.path().join("ocd.log");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = RotatingLogFile::open(link.clone(), 4096, 2).unwrap_err();
        assert_eq!(err.code(), ErrorCode::PlatformUnavailable);
        assert_eq!(
            read_recent_log_lines(&link, 10, 1024).unwrap_err().code(),
            ErrorCode::PlatformUnavailable
        );
    }

    #[test]
    fn operator_logger_redacts_json_escaped_boundary_and_preserves_numeric_fields() {
        let escaped_secret = "tok\"en\\with\nnewline";
        let boundary_secret = "BOUNDARY_SECRET_TOKEN_0123456789";
        let mut redactor = Redactor::new();
        redactor.register_str(escaped_secret);
        redactor.register_str(boundary_secret);
        redactor.register_str("42");

        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("ocd.log");
        let shared = Arc::new(RwLock::new(redactor.clone()));
        let config = LoggingConfig {
            level: LogLevel::Info,
            format: LogFormat::Json,
            max_file_bytes: 1024 * 1024,
            max_rotated_files: 1,
        };
        let subscriber =
            build_operator_subscriber(&config, Some(&log_path), false, shared).unwrap();
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(
                status = 42_u64,
                token = "42",
                escaped = escaped_secret,
                "structured redaction test"
            );
            let padding = "a".repeat(MAX_LOG_EVENT_BYTES - 80);
            tracing::info!(pad = %padding, leak = boundary_secret, "boundary test");
        });

        let contents = fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 2);

        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["fields"]["status"], 42);
        assert_eq!(first["fields"]["token"], "[REDACTED]");
        assert_eq!(first["fields"]["escaped"], "[REDACTED]");
        assert!(!lines[0].contains("tok\\\"en"));

        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(second["fields"]["truncated"], true);
        assert!(!lines[1].contains("BOUNDARY_SECRET"));
        assert!(lines[1].len() <= MAX_LOG_EVENT_BYTES);
    }
}
