//! Cross-chunk secret redaction and bounded build log persistence.

use open_compute_core::{ErrorCode, PlatformError, Redactor};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

/// Maximum persisted log bytes per build job (2 MiB).
pub(crate) const MAX_BUILD_LOG_BYTES: usize = 2 * 1024 * 1024;
/// Maximum lines returned by the build logs HTTP API.
pub(crate) const MAX_BUILD_LOG_LINES: usize = 4096;

/// Streaming redactor that buffers an overlap tail between chunks so secrets split
/// across arbitrary chunk boundaries (even 1-byte chunks) never leak.
#[derive(Clone, Debug)]
pub struct ChunkedRedactor {
    redactor: Redactor,
    max_secret_len: usize,
    pending: Vec<u8>,
}

impl ChunkedRedactor {
    /// Construct a streaming redactor from a base [`Redactor`] and explicit secret byte lengths.
    #[must_use]
    pub fn new(redactor: Redactor, max_secret_len: usize) -> Self {
        Self {
            redactor,
            max_secret_len,
            pending: Vec::new(),
        }
    }

    /// Register an additional UTF-8 secret into this streaming redactor.
    pub fn register_str(&mut self, value: &str) {
        if value.is_empty() {
            return;
        }
        self.max_secret_len = self.max_secret_len.max(value.len());
        self.redactor.register_str(value);
    }

    /// Feed a chunk and return the safely redacted prefix bytes ready for emission.
    pub fn push_chunk(&mut self, chunk: &[u8]) -> Vec<u8> {
        if chunk.is_empty() {
            return Vec::new();
        }
        if self.max_secret_len <= 1 {
            return self.redactor.redact_bytes(chunk);
        }
        self.pending.extend_from_slice(chunk);
        // Redact the full buffered window first so any complete secret spanning the boundary is replaced immediately.
        let redacted = self.redactor.redact_bytes(&self.pending);
        let keep = self.max_secret_len.saturating_sub(1);
        if redacted.len() <= keep {
            self.pending = redacted;
            return Vec::new();
        }
        let emit_len = redacted.len() - keep;
        let emitted = redacted[..emit_len].to_vec();
        self.pending = redacted[emit_len..].to_vec();
        emitted
    }

    /// Flush any remaining buffered tail bytes at end-of-stream.
    pub fn finish(&mut self) -> Vec<u8> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        let tail = std::mem::take(&mut self.pending);
        self.redactor.redact_bytes(&tail)
    }
}

/// Bounded in-memory + disk build log collector scrubbed across chunks.
pub struct BuildLogBuffer {
    redactor: ChunkedRedactor,
    bytes: Vec<u8>,
    truncated: bool,
    max_bytes: usize,
}

impl BuildLogBuffer {
    #[must_use]
    pub fn new(redactor: ChunkedRedactor) -> Self {
        Self::with_limit(redactor, MAX_BUILD_LOG_BYTES)
    }

    #[must_use]
    pub fn with_limit(redactor: ChunkedRedactor, max_bytes: usize) -> Self {
        Self {
            redactor,
            bytes: Vec::new(),
            truncated: false,
            max_bytes,
        }
    }

    /// Append raw output bytes through the cross-chunk redactor.
    pub fn push_bytes(&mut self, chunk: &[u8]) {
        let scrubbed = self.redactor.push_chunk(chunk);
        self.append_scrubbed(&scrubbed);
    }

    /// Append a line through the cross-chunk redactor.
    pub fn push_line(&mut self, line: &str) {
        self.push_bytes(line.as_bytes());
        self.push_bytes(b"\n");
    }

    /// Finish redaction and return `(scrubbed_bytes, truncated)`.
    pub fn finish(mut self) -> (Vec<u8>, bool) {
        let tail = self.redactor.finish();
        self.append_scrubbed(&tail);
        (self.bytes, self.truncated)
    }

    fn append_scrubbed(&mut self, scrubbed: &[u8]) {
        if scrubbed.is_empty() || self.truncated {
            return;
        }
        let remaining = self.max_bytes.saturating_sub(self.bytes.len());
        if scrubbed.len() <= remaining {
            self.bytes.extend_from_slice(scrubbed);
        } else {
            self.bytes.extend_from_slice(&scrubbed[..remaining]);
            self.truncated = true;
        }
    }
}

/// Content-addressed local storage for scrubbed build logs.
#[derive(Clone, Debug)]
pub struct BuildLogStore {
    root: PathBuf,
}

impl BuildLogStore {
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Persist scrubbed build log bytes atomically and return their lowercase SHA-256 hex digest.
    pub fn store(&self, scrubbed_bytes: &[u8]) -> Result<String, PlatformError> {
        if scrubbed_bytes.len() > MAX_BUILD_LOG_BYTES {
            return Err(PlatformError::new(
                ErrorCode::BundleTooLarge,
                "build log exceeds size limit",
            ));
        }
        open_compute_storage::fs::ensure_dir_secure(&self.root)?;
        let digest = hex::encode(Sha256::digest(scrubbed_bytes));
        let path = self.path_for(&digest)?;
        if !path.exists() {
            open_compute_storage::fs::atomic_write(&path, scrubbed_bytes)?;
        }
        Ok(digest)
    }

    /// Read a previously stored scrubbed build log into lines (bounded by [`MAX_BUILD_LOG_LINES`]).
    pub fn read_lines(&self, sha256: &str) -> Result<(Vec<String>, bool), PlatformError> {
        let path = self.path_for(sha256)?;
        let bytes = fs::read(&path).map_err(|_| {
            PlatformError::new(ErrorCode::ResourceNotFound, "build log artifact not found")
        })?;
        let text = String::from_utf8_lossy(&bytes);
        let mut lines = Vec::new();
        let mut truncated = false;
        for line in text.lines() {
            if lines.len() >= MAX_BUILD_LOG_LINES {
                truncated = true;
                break;
            }
            lines.push(line.to_owned());
        }
        Ok((lines, truncated))
    }

    fn path_for(&self, sha256: &str) -> Result<PathBuf, PlatformError> {
        if sha256.len() != 64
            || !sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "invalid build log digest",
            ));
        }
        Ok(self.root.join(format!("{sha256}.log")))
    }
}

/// Helper to build a [`BuildLogStore`] inside an instance's data directory.
#[must_use]
pub(crate) fn instance_build_log_store(data_root: &Path) -> BuildLogStore {
    BuildLogStore::new(data_root.join("build-logs"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_redactor_scrubs_secrets_split_across_1_byte_and_arbitrary_chunks() {
        let secret = "oc_secret_987654321_very_sensitive";
        let payload = format!("deploying with token={secret} done!\nsecond={secret}");

        for chunk_size in [1, 2, 3, 5, 7, 13, 64] {
            let mut redactor = ChunkedRedactor::new(Redactor::new(), 0);
            redactor.register_str(secret);
            let mut out = Vec::new();
            for chunk in payload.as_bytes().chunks(chunk_size) {
                out.extend_from_slice(&redactor.push_chunk(chunk));
            }
            out.extend_from_slice(&redactor.finish());
            let text = String::from_utf8(out).unwrap();
            assert!(
                !text.contains(secret),
                "secret leaked with chunk_size={chunk_size}: {text}"
            );
            assert!(text.contains("token=[REDACTED] done!"));
            assert!(text.contains("second=[REDACTED]"));
        }
    }

    #[test]
    fn build_log_store_persists_and_reads_by_sha256() {
        let temp = tempfile::tempdir().unwrap();
        let store = BuildLogStore::new(temp.path().join("logs"));
        let mut buf = BuildLogBuffer::new(ChunkedRedactor::new(Redactor::new(), 0));
        buf.push_line("step 1: inspect");
        buf.push_line("step 2: publish");
        let (bytes, truncated) = buf.finish();
        assert!(!truncated);
        let sha = store.store(&bytes).unwrap();
        let (lines, lines_truncated) = store.read_lines(&sha).unwrap();
        assert!(!lines_truncated);
        assert_eq!(lines, vec!["step 1: inspect", "step 2: publish"]);
    }
}
