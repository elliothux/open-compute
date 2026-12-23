//! Bounded control-fd (Unix) / control-handle (Windows) listen-event parser.

use open_compute_core::{ErrorCode, PlatformError};
use serde::Deserialize;

const MAX_LINE: usize = 4096;
const MAX_TOTAL: usize = 16 * 1024;

/// Successful HTTP/HTTPS listen report from workerd.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ListenEvent;

/// Successful loopback HTTPS listen report from workerd on Windows.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ListenEvent {
    pub(crate) port: u16,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListenMessage {
    event: String,
    socket: String,
    port: u64,
    #[serde(default)]
    address: Option<String>,
}

#[derive(Debug)]
pub(crate) struct ControlParser {
    buf: Vec<u8>,
    seen: bool,
    listen: Option<ListenEvent>,
    total: usize,
}

impl ControlParser {
    pub(crate) fn new() -> Self {
        Self {
            buf: Vec::new(),
            seen: false,
            listen: None,
            total: 0,
        }
    }

    pub(crate) fn listen(&self) -> Option<ListenEvent> {
        self.listen
    }

    pub(crate) fn accepted(&self) -> bool {
        self.seen
    }

    pub(crate) fn push(&mut self, chunk: &[u8]) -> Result<(), PlatformError> {
        self.total = self.total.saturating_add(chunk.len());
        if self.total > MAX_TOTAL {
            return Err(malformed("control-fd output exceeded the size bound"));
        }
        if self.buf.len().saturating_add(chunk.len()) > MAX_TOTAL {
            return Err(malformed("control-fd output exceeded the size bound"));
        }
        self.buf.extend_from_slice(chunk);
        loop {
            let Some(idx) = self.buf.iter().position(|b| *b == b'\n') else {
                if self.buf.len() > MAX_LINE {
                    return Err(malformed("control-fd line exceeded the size bound"));
                }
                break;
            };
            let mut line: Vec<u8> = self.buf.drain(..=idx).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.is_empty() {
                continue;
            }
            if line.len() > MAX_LINE {
                return Err(malformed("control-fd line exceeded the size bound"));
            }
            self.handle_line(&line)?;
        }
        Ok(())
    }
}

impl ControlParser {
    fn handle_line(&mut self, line: &[u8]) -> Result<(), PlatformError> {
        let text = std::str::from_utf8(line)
            .map_err(|_| malformed("control-fd line is not valid UTF-8"))?;
        let msg: ListenMessage = serde_json::from_str(text)
            .map_err(|_| malformed("control-fd line is not a valid listen message"))?;
        if msg.event != "listen" {
            return Err(malformed(
                "control-fd event is not the expected listen event",
            ));
        }
        if msg.socket != "http" {
            return Err(malformed("control-fd listen socket is not http"));
        }
        #[cfg(unix)]
        {
            if msg.port != 0
                || msg
                    .address
                    .as_deref()
                    .is_some_and(|address| !address.starts_with("unix:/"))
            {
                return Err(malformed("control-fd listen address is not a Unix socket"));
            }
            if self.seen {
                return Err(malformed("control-fd emitted a duplicate listen event"));
            }
            self.seen = true;
            self.listen = Some(ListenEvent);
        }
        #[cfg(windows)]
        {
            let Ok(port) = u16::try_from(msg.port) else {
                return Err(malformed("control-handle listen port is invalid"));
            };
            if port == 0 {
                return Err(malformed("control-handle listen port must be nonzero"));
            }
            if let Some(address) = msg.address.as_deref() {
                let Ok(parsed) = address.parse::<std::net::SocketAddr>() else {
                    return Err(malformed(
                        "control-handle listen address is not a loopback socket address",
                    ));
                };
                if !parsed.ip().is_loopback() || parsed.port() != port {
                    return Err(malformed(
                        "control-handle listen address is not a matching loopback address",
                    ));
                }
            }
            if self.seen {
                return Err(malformed("control-handle emitted a duplicate listen event"));
            }
            self.seen = true;
            self.listen = Some(ListenEvent { port });
        }
        Ok(())
    }
}

fn malformed(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::RuntimeExitedBeforeReady, message)
}

#[cfg(all(test, unix))]
#[path = "control_tests.rs"]
mod tests;

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn accepts_unique_nonzero_loopback_port() {
        let mut p = ControlParser::new();
        p.push(br#"{"event":"listen","socket":"http","port":43123}"#)
            .unwrap();
        p.push(b"\n").unwrap();
        assert_eq!(p.listen(), Some(ListenEvent { port: 43123 }));
        assert!(p.accepted());
        assert!(
            p.push(b"{\"event\":\"listen\",\"socket\":\"http\",\"port\":43123}\n")
                .is_err()
        );
    }

    #[test]
    fn rejects_zero_non_loopback_wrong_socket_and_oversized() {
        for bad in [
            b"{\"event\":\"listen\",\"socket\":\"http\",\"port\":0}\n".as_slice(),
            b"{\"event\":\"listen\",\"socket\":\"https\",\"port\":43123}\n".as_slice(),
            b"{\"event\":\"listen\",\"socket\":\"http\",\"port\":70000}\n".as_slice(),
            b"{\"event\":\"listen\",\"socket\":\"http\",\"port\":43123,\"address\":\"8.8.8.8:43123\"}\n".as_slice(),
            b"{\"event\":\"listen\",\"socket\":\"http\",\"port\":43123,\"address\":\"127.0.0.1:9999\"}\n".as_slice(),
            b"not-json\n".as_slice(),
        ] {
            let mut p = ControlParser::new();
            assert!(p.push(bad).is_err(), "expected rejection for {bad:?}");
        }
        let mut p = ControlParser::new();
        let mut big = vec![b'x'; 5000];
        big.push(b'\n');
        assert!(p.push(&big).is_err());
    }
}
