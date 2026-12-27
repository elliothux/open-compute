//! Bounded Docker 8-byte multiplexed stdout/stderr log demuxer.

use super::{
    contract::{BrokerContainerLogEntry, BrokerLogStream, BrokerLogsQuery, invalid},
    engine::EngineResponse,
};
use futures::StreamExt as _;
use open_compute_core::PlatformError;
use std::time::Duration;

pub(super) const DEFAULT_MAX_LOG_BYTES: usize = 256 * 1024;
pub(crate) const MAX_LOG_BYTES: usize = 512 * 1024;
pub(super) const DEFAULT_MAX_LOG_LINES: usize = 512;
pub(crate) const MAX_LOG_LINES: usize = 1_024;
pub(super) const MAX_LOG_LINE_BYTES: usize = 16 * 1024;
pub(super) const LOG_READ_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct LineBuffer {
    bytes: Vec<u8>,
    truncated: bool,
}

impl LineBuffer {
    fn push_slice(
        &mut self,
        stream: BrokerLogStream,
        mut slice: &[u8],
        max_line_bytes: usize,
        max_lines: usize,
        entries: &mut Vec<BrokerContainerLogEntry>,
        stream_truncated: &mut bool,
    ) {
        while !slice.is_empty() {
            if entries.len() >= max_lines {
                *stream_truncated = true;
                return;
            }
            if let Some(newline_pos) = slice.iter().position(|byte| *byte == b'\n') {
                let segment = &slice[..newline_pos];
                self.append_bounded(segment, max_line_bytes);
                let entry = self.take_line(stream);
                entries.push(entry);
                slice = &slice[newline_pos + 1..];
            } else {
                self.append_bounded(slice, max_line_bytes);
                return;
            }
        }
    }

    fn append_bounded(&mut self, segment: &[u8], max_line_bytes: usize) {
        if self.truncated {
            return;
        }
        let remaining = max_line_bytes.saturating_sub(self.bytes.len());
        if segment.len() <= remaining {
            self.bytes.extend_from_slice(segment);
        } else {
            self.bytes.extend_from_slice(&segment[..remaining]);
            self.truncated = true;
        }
    }

    fn take_line(&mut self, stream: BrokerLogStream) -> BrokerContainerLogEntry {
        let mut raw = std::mem::take(&mut self.bytes);
        let truncated = std::mem::take(&mut self.truncated);
        if raw.last() == Some(&b'\r') {
            raw.pop();
        }
        // If we truncated mid-UTF-8 code point, trim trailing incomplete bytes cleanly.
        if truncated {
            trim_incomplete_utf8_tail(&mut raw);
        }
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (timestamp_ms, timestamp_sub_ms_ns, message) = parse_docker_timestamp(&text);
        BrokerContainerLogEntry {
            stream,
            timestamp_ms,
            timestamp_sub_ms_ns,
            message,
            truncated,
        }
    }

    fn flush(
        &mut self,
        stream: BrokerLogStream,
        max_lines: usize,
        entries: &mut Vec<BrokerContainerLogEntry>,
        stream_truncated: &mut bool,
    ) {
        if self.bytes.is_empty() && !self.truncated {
            return;
        }
        if entries.len() >= max_lines {
            *stream_truncated = true;
            self.bytes.clear();
            self.truncated = false;
            return;
        }
        entries.push(self.take_line(stream));
    }
}

fn trim_incomplete_utf8_tail(bytes: &mut Vec<u8>) {
    if bytes.is_empty() {
        return;
    }
    let inspect_start = bytes.len().saturating_sub(4);
    if let Err(err) = std::str::from_utf8(&bytes[inspect_start..])
        && err.error_len().is_none()
    {
        bytes.truncate(inspect_start + err.valid_up_to());
    }
}

fn parse_docker_timestamp(line: &str) -> (Option<i64>, Option<u32>, String) {
    let Some((prefix, rest)) = line.split_once(' ') else {
        return (None, None, line.to_owned());
    };
    if prefix.len() < 20 || prefix.len() > 64 {
        return (None, None, line.to_owned());
    }
    let Ok(timestamp) = prefix.parse::<jiff::Timestamp>() else {
        return (None, None, line.to_owned());
    };
    let nanos = timestamp.as_nanosecond();
    let ms = i64::try_from(nanos.div_euclid(1_000_000)).ok();
    let sub_ms_ns = u32::try_from(nanos.rem_euclid(1_000_000)).ok();
    (ms, sub_ms_ns, rest.to_owned())
}

enum ParseState {
    Header {
        buf: [u8; 8],
        filled: usize,
    },
    Payload {
        stream: BrokerLogStream,
        remaining: usize,
    },
}

/// Incremental bounded demultiplexer for Docker's 8-byte multiplexed log framing.
pub(super) struct DockerLogDemuxer {
    state: ParseState,
    stdout: LineBuffer,
    stderr: LineBuffer,
    entries: Vec<BrokerContainerLogEntry>,
    max_bytes: usize,
    max_lines: usize,
    max_line_bytes: usize,
    bytes_read: usize,
    truncated: bool,
}

impl DockerLogDemuxer {
    pub(super) fn new(max_bytes: usize, max_lines: usize, max_line_bytes: usize) -> Self {
        Self {
            state: ParseState::Header {
                buf: [0; 8],
                filled: 0,
            },
            stdout: LineBuffer::default(),
            stderr: LineBuffer::default(),
            entries: Vec::new(),
            max_bytes: max_bytes.min(MAX_LOG_BYTES),
            max_lines: max_lines.min(MAX_LOG_LINES),
            max_line_bytes: max_line_bytes.min(MAX_LOG_LINE_BYTES),
            bytes_read: 0,
            truncated: false,
        }
    }

    /// Feed a raw chunk from Docker's `/containers/{id}/logs` response body.
    ///
    /// Returns `Ok(true)` if reading can continue, `Ok(false)` when byte or line caps
    /// were reached cleanly (marking `truncated`), or `Err` on malformed framing.
    pub(super) fn push(&mut self, mut chunk: &[u8]) -> Result<bool, PlatformError> {
        if self.truncated {
            return Ok(false);
        }
        while !chunk.is_empty() {
            if self.entries.len() >= self.max_lines {
                self.truncated = true;
                return Ok(false);
            }
            let remaining_budget = self.max_bytes.saturating_sub(self.bytes_read);
            if remaining_budget == 0 {
                self.truncated = true;
                return Ok(false);
            }
            if chunk.len() > remaining_budget {
                chunk = &chunk[..remaining_budget];
                self.truncated = true;
            }
            match &mut self.state {
                ParseState::Header { buf, filled } => {
                    let need = 8 - *filled;
                    let take = need.min(chunk.len());
                    buf[*filled..*filled + take].copy_from_slice(&chunk[..take]);
                    *filled += take;
                    self.bytes_read += take;
                    chunk = &chunk[take..];
                    if *filled == 8 {
                        let stream = match buf[0] {
                            1 => BrokerLogStream::Stdout,
                            2 => BrokerLogStream::Stderr,
                            _ => return Err(invalid()),
                        };
                        if buf[1..4] != [0, 0, 0] {
                            return Err(invalid());
                        }
                        let payload_len =
                            usize::try_from(u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]))
                                .map_err(|_| invalid())?;
                        if payload_len == 0 {
                            self.state = ParseState::Header {
                                buf: [0; 8],
                                filled: 0,
                            };
                        } else {
                            self.state = ParseState::Payload {
                                stream,
                                remaining: payload_len,
                            };
                        }
                    }
                }
                ParseState::Payload { stream, remaining } => {
                    let take = (*remaining).min(chunk.len());
                    let segment = &chunk[..take];
                    let stream_kind = *stream;
                    let buffer = match stream_kind {
                        BrokerLogStream::Stdout => &mut self.stdout,
                        BrokerLogStream::Stderr => &mut self.stderr,
                    };
                    buffer.push_slice(
                        stream_kind,
                        segment,
                        self.max_line_bytes,
                        self.max_lines,
                        &mut self.entries,
                        &mut self.truncated,
                    );
                    *remaining -= take;
                    self.bytes_read += take;
                    chunk = &chunk[take..];
                    if *remaining == 0 {
                        self.state = ParseState::Header {
                            buf: [0; 8],
                            filled: 0,
                        };
                    }
                    if self.truncated {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(!self.truncated)
    }

    /// Finish demuxing at stream EOF.
    pub(super) fn finish(mut self) -> Result<(Vec<BrokerContainerLogEntry>, bool), PlatformError> {
        if !self.truncated {
            match self.state {
                ParseState::Header { filled: 0, .. } => {}
                ParseState::Header { .. } | ParseState::Payload { .. } => {
                    return Err(invalid());
                }
            }
            self.stdout.flush(
                BrokerLogStream::Stdout,
                self.max_lines,
                &mut self.entries,
                &mut self.truncated,
            );
            self.stderr.flush(
                BrokerLogStream::Stderr,
                self.max_lines,
                &mut self.entries,
                &mut self.truncated,
            );
        } else {
            // When the aggregate byte/line budget cut reading short, never emit an
            // incomplete buffered tail as a complete (`truncated: false`) log entry.
            if self.stdout.truncated {
                self.stdout.flush(
                    BrokerLogStream::Stdout,
                    self.max_lines,
                    &mut self.entries,
                    &mut self.truncated,
                );
            }
            if self.stderr.truncated {
                self.stderr.flush(
                    BrokerLogStream::Stderr,
                    self.max_lines,
                    &mut self.entries,
                    &mut self.truncated,
                );
            }
        }
        if self.entries.iter().any(|entry| entry.truncated) {
            self.truncated = true;
        }
        Ok((self.entries, self.truncated))
    }
}

pub(super) async fn demux_engine_response(
    response: EngineResponse,
    query: &BrokerLogsQuery,
) -> Result<(Vec<BrokerContainerLogEntry>, bool), PlatformError> {
    let max_bytes = query.max_bytes.unwrap_or(DEFAULT_MAX_LOG_BYTES);
    let max_lines = query.max_lines.unwrap_or(DEFAULT_MAX_LOG_LINES);
    let mut demuxer = DockerLogDemuxer::new(max_bytes, max_lines, MAX_LOG_LINE_BYTES);
    let mut stream = std::pin::pin!(response.bytes_stream());
    let deadline = tokio::time::Instant::now() + LOG_READ_TIMEOUT;
    loop {
        let next = tokio::time::timeout_at(deadline, stream.next())
            .await
            .map_err(|_| invalid())?;
        let Some(part) = next else { break };
        let part = part.map_err(|_| invalid())?;
        if !demuxer.push(&part)? {
            break;
        }
    }
    demuxer.finish()
}
