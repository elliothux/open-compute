//! Supervisor state machine snapshot.

use open_compute_core::error::ReadinessReason;
use open_compute_core::ids::StartupId;
use serde::Serialize;
use std::fmt::{Debug, Formatter};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::SystemTime;

/// Typed private ingress endpoint for a running workerd generation.
#[derive(Clone)]
pub enum IngressEndpoint {
    /// Absolute private Unix domain socket (Unix).
    #[cfg(unix)]
    Unix(std::path::PathBuf),
    /// Ephemeral loopback HTTPS endpoint with per-generation mTLS (Windows / loopback).
    LoopbackHttps {
        /// Loopback socket address reported via `--control-handle`.
        addr: SocketAddr,
        /// Per-generation mTLS client configuration.
        tls_client_config: Arc<rustls::ClientConfig>,
        /// Expected certificate DNS SAN (`ingress.open-compute.internal`).
        server_name: rustls::pki_types::ServerName<'static>,
    },
}

impl PartialEq for IngressEndpoint {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            #[cfg(unix)]
            (Self::Unix(a), Self::Unix(b)) => a == b,
            (
                Self::LoopbackHttps {
                    addr: a_addr,
                    tls_client_config: a_cfg,
                    server_name: a_name,
                },
                Self::LoopbackHttps {
                    addr: b_addr,
                    tls_client_config: b_cfg,
                    server_name: b_name,
                },
            ) => a_addr == b_addr && a_name == b_name && Arc::ptr_eq(a_cfg, b_cfg),
            #[cfg(unix)]
            _ => false,
        }
    }
}

impl Eq for IngressEndpoint {}

impl Debug for IngressEndpoint {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(unix)]
            Self::Unix(_) => f.debug_tuple("Unix").field(&"[REDACTED]").finish(),
            Self::LoopbackHttps { addr, .. } => f
                .debug_struct("LoopbackHttps")
                .field("port", &addr.port())
                .finish_non_exhaustive(),
        }
    }
}

/// Active endpoint lease for one running workerd generation.
///
/// Dropping this value releases its in-flight work guard, allowing bounded
/// graceful drain or lazy idle shutdown once all active requests complete.
#[derive(Debug)]
pub struct WorkerdEndpoint {
    /// Private Unix ingress socket path (Unix).
    #[cfg(unix)]
    pub socket_path: std::path::PathBuf,
    /// Private typed ingress endpoint (Unix socket or loopback mTLS HTTPS).
    pub ingress: IngressEndpoint,
    /// Running generation identifier.
    pub startup_id: Option<StartupId>,
    /// In-flight work guard preventing drain or idle shutdown while held.
    pub work_guard: super::ActiveWorkGuard,
}

/// Documented workerd supervisor states.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SupervisorState {
    /// No child is running.
    Stopped,
    /// Runtime is verified and ready to start on demand; no child process is spawned.
    Dormant,
    /// Spawn and readiness handshake in progress.
    Starting,
    /// Control-fd listen and probe succeeded.
    Running,
    /// Waiting to retry after a retryable failure.
    BackingOff,
    /// Restart budget exhausted or a permanent dependency failure.
    Failed,
    /// Drain window before shutdown escalation.
    Draining,
    /// Graceful drain / forced termination in progress.
    Stopping,
}

impl SupervisorState {
    /// Stable uppercase token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "STOPPED",
            Self::Dormant => "DORMANT",
            Self::Starting => "STARTING",
            Self::Running => "RUNNING",
            Self::BackingOff => "BACKING_OFF",
            Self::Failed => "FAILED",
            Self::Draining => "DRAINING",
            Self::Stopping => "STOPPING",
        }
    }
}

/// Sanitized child exit, never containing logs or tokens.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SanitizedExit {
    /// Process exit code if it exited.
    pub code: Option<i32>,
    /// POSIX signal if terminated by signal.
    pub signal: Option<i32>,
    /// Whether this failure may consume restart budget and retry.
    pub retryable: bool,
    /// Stable error code string.
    pub code_name: String,
}

/// Operator-safe supervisor snapshot.
#[derive(Clone, PartialEq, Serialize)]
pub struct SupervisorSnapshot {
    /// Current state.
    pub state: SupervisorState,
    /// Stable readiness reason.
    pub reason: ReadinessReason,
    /// Last state transition time.
    pub last_transition_at: SystemTime,
    /// Spawn attempt counter for the current generation window.
    pub attempt: u32,
    /// Last sanitized exit.
    pub last_exit: Option<SanitizedExit>,
    /// Runtime generation that produced [`Self::last_exit`].
    pub last_exit_startup_id: Option<StartupId>,
    /// Next retry instant while backing off.
    pub next_retry_at: Option<SystemTime>,
    /// Child PID while a process exists.
    pub pid: Option<i32>,
    /// Child process group (Unix) or PID (Windows) while a process exists.
    pub pgid: Option<i32>,
    /// Build-time binary pin.
    pub binary_digest: String,
    /// Compiled config input digest.
    pub config_digest: String,
    /// Current or last [`StartupId`].
    pub startup_id: Option<StartupId>,
    /// Sanitized low-cardinality evidence kind from the latest accepted generation
    /// suspicion; cleared when a new generation starts. Never URLs, tokens, or raw errors.
    pub last_suspicion: Option<&'static str>,
    /// Private Unix ingress endpoint, omitted from public status and Debug.
    #[serde(skip)]
    pub ingress_socket: Option<std::path::PathBuf>,
    /// Private typed ingress endpoint (Unix socket or loopback mTLS HTTPS).
    #[serde(skip)]
    pub ingress_endpoint: Option<IngressEndpoint>,
}

impl Debug for SupervisorSnapshot {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SupervisorSnapshot")
            .field("state", &self.state)
            .field("reason", &self.reason)
            .field("last_transition_at", &self.last_transition_at)
            .field("attempt", &self.attempt)
            .field("last_exit", &self.last_exit)
            .field("last_exit_startup_id", &self.last_exit_startup_id)
            .field("next_retry_at", &self.next_retry_at)
            .field("pid", &self.pid)
            .field("pgid", &self.pgid)
            .field("binary_digest", &self.binary_digest)
            .field("config_digest", &self.config_digest)
            .field("startup_id", &self.startup_id)
            .finish_non_exhaustive()
    }
}

impl SupervisorSnapshot {
    pub(crate) fn initial(now: SystemTime, binary_digest: String) -> Self {
        Self {
            state: SupervisorState::Stopped,
            reason: ReadinessReason::Starting,
            last_transition_at: now,
            attempt: 0,
            last_exit: None,
            last_exit_startup_id: None,
            next_retry_at: None,
            pid: None,
            pgid: None,
            binary_digest,
            config_digest: String::new(),
            startup_id: None,
            last_suspicion: None,
            ingress_socket: None,
            ingress_endpoint: None,
        }
    }
}
