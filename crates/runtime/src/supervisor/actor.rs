use super::*;

pub(super) struct Actor {
    pub(super) cmd_tx: mpsc::UnboundedSender<Command>,
    pub(super) runtime: VerifiedRuntime,
    pub(super) compiler: Arc<dyn ConfigCompiler>,
    pub(super) config: RuntimeConfig,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) jitter: Arc<dyn JitterRng>,
    pub(super) cmd_rx: mpsc::UnboundedReceiver<Command>,
    pub(super) watch_tx: watch::Sender<SupervisorSnapshot>,
    pub(super) snap: SupervisorSnapshot,
    pub(super) child: Option<LiveRuntime>,
    pub(super) in_flight: Option<InFlight>,
    pub(super) budget: RestartBudget,
    pub(super) consecutive_failures: u32,
    pub(super) shutting_down: bool,
    pub(super) owners: OwnerRegistry,
    pub(super) drain: Arc<drain::DrainTracker>,
    pub(super) pending_shutdown_acks: Vec<oneshot::Sender<()>>,
    pub(super) diagnostics: Arc<std::sync::Mutex<Option<ProcessDiagnostics>>>,
    pub(super) last_report: Option<OwnerCompletion>,
    pub(super) lease_path: Option<PathBuf>,
    pub(super) host_extension_broker: Option<HostExtensionBrokerRegistry>,
    pub(super) lease_active: bool,
    pub(super) recovery_failed: bool,
    pub(super) external_services: Arc<[ExternalServiceAddress]>,
    pub(super) directory_services: Arc<[DirectoryServicePath]>,
    pub(super) watchdog: Arc<std::sync::RwLock<WatchdogConfig>>,
    /// Single-flight functional probe for the Running generation.
    pub(super) probe_flight: Option<StartupId>,
    /// Consecutive failed liveness probes for the Running generation.
    pub(super) probe_failures: u32,
    /// Next periodic liveness probe due time; set only while Running.
    pub(super) next_periodic_probe_at: Option<std::time::SystemTime>,
    /// Single-flight callers waiting for the current or newly triggered start attempt.
    pub(super) pending_ensure_started: Vec<oneshot::Sender<Result<WorkerdEndpoint, PlatformError>>>,
    /// Wall-clock instant when the Running generation was first observed idle.
    pub(super) idle_since: Option<std::time::SystemTime>,
    /// Last observed drain activity sequence number while Running.
    pub(super) last_activity_seq: u64,
    #[cfg(windows)]
    pub(super) active_mtls: Arc<std::sync::Mutex<Option<Arc<crate::mtls::GenerationMtls>>>>,
    #[cfg(windows)]
    pub(super) preset_mtls: Option<Arc<crate::mtls::GenerationMtls>>,
}

impl Actor {
    pub(super) async fn run(mut self) {
        if let Some(path) = &self.lease_path {
            let path = path.clone();
            match tokio::task::spawn_blocking(move || recover_orphans(&path)).await {
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(_) => {
                    self.recovery_failed = true;
                    self.permanent_fail(ErrorCode::RuntimeInvalid);
                }
            }
        }
        let tick_interval = Duration::from_millis(20);
        let mut next_tick = tokio::time::Instant::now() + tick_interval;
        loop {
            if let Some(mut flight) = self.in_flight.take() {
                tokio::select! {
                    cmd = self.cmd_rx.recv() => {
                        self.in_flight = Some(flight);
                        let Some(cmd) = cmd else { break; };
                        self.handle(cmd).await;
                        if self.shutdown_is_terminal() {
                            break;
                        }
                    }
                    result = &mut flight.task => {
                        if let Ok(outcome) = result {
                            self.on_attempt_outcome(outcome).await;
                        }
                        if self.shutdown_is_terminal() {
                            break;
                        }
                    }
                    () = tokio::time::sleep_until(next_tick) => {
                        next_tick = tokio::time::Instant::now() + tick_interval;
                        self.in_flight = Some(flight);
                        self.on_tick().await;
                    }
                }
            } else {
                tokio::select! {
                    cmd = self.cmd_rx.recv() => {
                        let Some(cmd) = cmd else { break; };
                        self.handle(cmd).await;
                        if self.shutdown_is_terminal() {
                            break;
                        }
                    }
                    () = tokio::time::sleep_until(next_tick) => {
                        next_tick = tokio::time::Instant::now() + tick_interval;
                        self.on_tick().await;
                    }
                }
            }
            if tokio::time::Instant::now() >= next_tick {
                next_tick = tokio::time::Instant::now() + tick_interval;
                self.on_tick().await;
            }
        }
        self.force_stop().await;
        for ack in self.pending_shutdown_acks.drain(..) {
            let _ = ack.send(());
        }
        self.ack_pending_shutdowns();
    }

    fn shutdown_is_terminal(&self) -> bool {
        self.shutting_down
            && matches!(
                self.snap.state,
                SupervisorState::Stopped | SupervisorState::Failed
            )
    }

    pub(super) fn fail_closed_after_teardown(&mut self) {
        self.recovery_failed = true;
        self.permanent_fail(ErrorCode::RuntimeInvalid);
    }

    async fn on_tick(&mut self) {
        self.poll_running().await;
        self.maybe_idle_shutdown().await;
        if self.snap.state == SupervisorState::Running
            && self.probe_flight.is_none()
            && let Some(at) = self.next_periodic_probe_at
            && self.clock.now() >= at
            && let Some(startup_id) = self.snap.startup_id
        {
            self.launch_functional_probe(startup_id);
        }
        if self.snap.state == SupervisorState::BackingOff
            && let Some(at) = self.snap.next_retry_at
            && self.clock.now() >= at
            && !self.shutting_down
            && !self.recovery_failed
            && self.in_flight.is_none()
        {
            self.begin_attempt();
        }
    }

    fn ack_pending_shutdowns(&mut self) {
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                Command::Shutdown { ack: Some(ack) } => {
                    let _ = ack.send(());
                }
                Command::EnsureStarted { reply } => {
                    let _ = reply.send(Err(runtime_unavailable()));
                }
                _ => {}
            }
        }
    }

    async fn handle(&mut self, cmd: Command) {
        match cmd {
            Command::Start => {
                if self.recovery_failed {
                    return;
                }
                if matches!(
                    self.snap.state,
                    SupervisorState::Stopped | SupervisorState::Dormant | SupervisorState::Failed
                ) && !self.shutting_down
                    && self.in_flight.is_none()
                {
                    self.budget = RestartBudget::new();
                    self.consecutive_failures = 0;
                    self.begin_attempt();
                }
            }
            Command::EnterDormant => {
                if self.recovery_failed || self.shutting_down {
                    return;
                }
                if self.snap.state == SupervisorState::Stopped
                    && self.in_flight.is_none()
                    && self.child.is_none()
                {
                    self.idle_since = None;
                    self.transition(SupervisorState::Dormant, ReadinessReason::Ready, None, None);
                }
            }
            Command::EnsureStarted { reply } => {
                if self.shutting_down || self.recovery_failed {
                    let _ = reply.send(Err(runtime_unavailable()));
                    return;
                }
                match self.snap.state {
                    SupervisorState::Running => {
                        let work_guard = self.drain.enter();
                        self.idle_since = None;
                        self.last_activity_seq = self.drain.activity_seq();
                        let response = endpoint_from_snapshot(&self.snap, work_guard)
                            .ok_or_else(runtime_unavailable);
                        let _ = reply.send(response);
                    }
                    SupervisorState::Starting => {
                        self.pending_ensure_started.push(reply);
                    }
                    SupervisorState::Dormant | SupervisorState::Stopped => {
                        self.pending_ensure_started.push(reply);
                        if self.in_flight.is_none() {
                            self.begin_attempt();
                        }
                    }
                    SupervisorState::BackingOff => {
                        if let Some(at) = self.snap.next_retry_at
                            && self.clock.now() >= at
                            && self.in_flight.is_none()
                        {
                            self.pending_ensure_started.push(reply);
                            self.begin_attempt();
                        } else {
                            let _ = reply.send(Err(runtime_unavailable()));
                        }
                    }
                    SupervisorState::Failed
                    | SupervisorState::Draining
                    | SupervisorState::Stopping => {
                        let _ = reply.send(Err(runtime_unavailable()));
                    }
                }
            }
            Command::SuspectUnhealthy {
                startup_id,
                evidence,
            } => self.handle_suspicion(startup_id, evidence),
            Command::FunctionalProbeResult {
                startup_id,
                healthy,
            } => {
                self.handle_probe_result(startup_id, healthy).await;
            }
            Command::RotateGeneration { ack } => {
                let _ = ack.send(self.rotate_generation().await);
            }
            #[cfg(any(test, feature = "test-support"))]
            Command::ForceRestartForTest => {
                if self.snap.state == SupervisorState::Running {
                    match self.teardown_child().await {
                        Ok(report) => {
                            self.fail_or_backoff(
                                ErrorCode::RuntimeExitedInFlight,
                                true,
                                report.as_ref(),
                            )
                            .await;
                        }
                        Err(_) => self.fail_closed_after_teardown(),
                    }
                }
            }
            Command::BeginDrain => {
                self.shutting_down = true;
                self.fail_pending_ensure_started();
                if self.cancel_attempt().await.is_err() {
                    self.fail_closed_after_teardown();
                } else {
                    self.graceful_stop().await;
                }
            }
            Command::Shutdown { ack } => {
                self.shutting_down = true;
                self.fail_pending_ensure_started();
                if let Some(ack) = ack {
                    self.pending_shutdown_acks.push(ack);
                }
                if self.cancel_attempt().await.is_err() {
                    self.fail_closed_after_teardown();
                } else {
                    self.graceful_stop().await;
                }
            }
        }
    }

    pub(super) fn begin_attempt(&mut self) {
        self.last_report = None;
        self.idle_since = None;
        self.transition(
            SupervisorState::Starting,
            ReadinessReason::RuntimeStarting,
            None,
            None,
        );
        self.snap.attempt = self.snap.attempt.saturating_add(1);
        self.publish();

        self.begin_generation_watchdog_state();
        let startup_id = StartupId::generate();
        let host_extension_fd = match &self.host_extension_broker {
            Some(registry) => match registry.prepare(startup_id) {
                Ok(fd) => Some(fd),
                Err(error) => {
                    self.permanent_fail(error.code());
                    return;
                }
            },
            None => None,
        };
        self.snap.startup_id = Some(startup_id);
        self.publish();

        let (cancel_tx, cancel_rx) = oneshot::channel();
        let compiler = self.compiler.clone();
        let runtime = self.runtime.clone();
        let startup = Duration::from_millis(self.config.startup_timeout_ms);
        #[cfg(windows)]
        let mtls = match &self.preset_mtls {
            Some(existing) => existing.clone(),
            None => match crate::mtls::GenerationMtls::generate() {
                Ok(generated) => Arc::new(generated),
                Err(error) => {
                    self.permanent_fail(error.code());
                    return;
                }
            },
        };
        #[cfg(windows)]
        {
            *self
                .active_mtls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(mtls.clone());
        }
        let task = tokio::spawn(run_attempt(
            compiler,
            startup_id,
            ChildStartOptions {
                runtime,
                startup,
                owners: self.owners.clone(),
                external_services: self.external_services.clone(),
                directory_services: self.directory_services.clone(),
                lease_path: self.lease_path.clone(),
                host_extension_fd,
                #[cfg(windows)]
                host_extension_publish: self
                    .host_extension_broker
                    .as_ref()
                    .map(|registry| (registry.clone(), startup_id)),
                #[cfg(windows)]
                mtls,
                #[cfg(windows)]
                do_router_client_mtls: None,
            },
            cancel_rx,
        ));
        self.in_flight = Some(InFlight {
            task,
            cancel: Some(cancel_tx),
        });
    }

    async fn cancel_attempt(&mut self) -> Result<(), PlatformError> {
        let Some(mut flight) = self.in_flight.take() else {
            return Ok(());
        };
        if let Some(cancel) = flight.cancel.take() {
            let _ = cancel.send(());
        }
        match flight.task.await {
            Ok(AttemptOutcome::Ready(live)) => {
                self.child = Some(*live);
                self.teardown_child().await?;
            }
            Ok(AttemptOutcome::Failed(fail)) => {
                if let Some(report) = fail.completion {
                    self.record_completion(report);
                }
                if let Some(pid) = fail.pid {
                    assert_reaped(Some(pid))?;
                }
            }
            Ok(AttemptOutcome::Cancelled) | Err(_) => {}
        }
        Ok(())
    }

    async fn on_attempt_outcome(&mut self, outcome: AttemptOutcome) {
        match outcome {
            AttemptOutcome::Ready(live) => {
                if self.shutting_down {
                    self.fail_pending_ensure_started();
                    self.child = Some(*live);
                    if self.teardown_child().await.is_err() {
                        self.fail_closed_after_teardown();
                    }
                    return;
                }
                self.consecutive_failures = 0;
                self.schedule_first_periodic_probe();
                self.snap.config_digest = live.config_digest.clone();
                self.snap.ingress_socket = Some(live.socket_path.clone());
                #[cfg(unix)]
                {
                    self.snap.ingress_endpoint =
                        Some(IngressEndpoint::Unix(live.socket_path.clone()));
                }
                #[cfg(windows)]
                {
                    self.snap.ingress_endpoint = live.ingress_endpoint.clone();
                }
                let pid = live.pid();
                let pgid = live.pgid();
                self.child = Some(*live);
                if self.persist_lease(pgid).is_err() {
                    let _ = self.teardown_child().await;
                    self.fail_closed_after_teardown();
                    return;
                }
                self.drain.unseal();
                self.idle_since = None;
                self.last_activity_seq = self.drain.activity_seq();
                self.transition(
                    SupervisorState::Running,
                    ReadinessReason::Ready,
                    Some(pid),
                    Some(pgid),
                );
                self.resolve_pending_ensure_started();
            }
            AttemptOutcome::Failed(fail) => {
                self.fail_pending_ensure_started();
                let report = fail.completion.clone();
                if let Some(report) = fail.completion {
                    self.record_completion(report);
                }
                if let Some(pid) = fail.pid
                    && assert_reaped(Some(pid)).is_err()
                {
                    self.fail_closed_after_teardown();
                    return;
                }
                self.snap.pid = None;
                self.snap.pgid = None;
                self.snap.ingress_socket = None;
                self.snap.ingress_endpoint = None;
                if self.shutting_down {
                    self.transition(
                        SupervisorState::Stopped,
                        ReadinessReason::Draining,
                        None,
                        None,
                    );
                    return;
                }
                let retryable = !is_permanent(fail.error.code());
                self.fail_or_backoff(fail.error.code(), retryable, report.as_ref())
                    .await;
            }
            AttemptOutcome::Cancelled => {
                self.fail_pending_ensure_started();
                if self.shutting_down {
                    self.transition(
                        SupervisorState::Stopped,
                        ReadinessReason::Draining,
                        None,
                        None,
                    );
                }
            }
        }
    }

    fn resolve_pending_ensure_started(&mut self) {
        if self.pending_ensure_started.is_empty() {
            return;
        }
        let mut any_served = false;
        for reply in self.pending_ensure_started.drain(..) {
            if reply.is_closed() {
                continue;
            }
            let work_guard = self.drain.enter();
            let response =
                endpoint_from_snapshot(&self.snap, work_guard).ok_or_else(runtime_unavailable);
            if reply.send(response).is_ok() {
                any_served = true;
            }
        }
        if any_served {
            self.idle_since = None;
        }
        self.last_activity_seq = self.drain.activity_seq();
    }

    fn fail_pending_ensure_started(&mut self) {
        for reply in self.pending_ensure_started.drain(..) {
            let _ = reply.send(Err(runtime_unavailable()));
        }
    }

    async fn maybe_idle_shutdown(&mut self) {
        if self.shutting_down
            || self.snap.state != SupervisorState::Running
            || self.config.startup_mode != WorkerStartupMode::Lazy
        {
            self.idle_since = None;
            return;
        }
        let Some(idle_shutdown_ms) = self.config.idle_shutdown_ms else {
            self.idle_since = None;
            return;
        };
        let seq = self.drain.activity_seq();
        if self.drain.workload_active_count() > 0
            || seq != self.last_activity_seq
            || !self.pending_ensure_started.is_empty()
            || self.probe_flight.is_some()
        {
            self.last_activity_seq = seq;
            self.idle_since = None;
            return;
        }
        let now = self.clock.now();
        let Some(since) = self.idle_since else {
            self.idle_since = Some(now);
            return;
        };
        if now.duration_since(since).unwrap_or_default() < Duration::from_millis(idle_shutdown_ms) {
            return;
        }
        if !self.drain.try_seal_if_idle() {
            self.last_activity_seq = self.drain.activity_seq();
            self.idle_since = None;
            return;
        }
        if self.drain.activity_seq() != seq {
            self.drain.unseal();
            self.last_activity_seq = self.drain.activity_seq();
            self.idle_since = None;
            return;
        }
        self.idle_since = None;
        match self.teardown_child().await {
            Ok(_) => {
                self.transition(SupervisorState::Dormant, ReadinessReason::Ready, None, None);
                self.drain.unseal();
            }
            Err(_) => {
                self.drain.unseal();
                self.fail_closed_after_teardown();
            }
        }
    }

    async fn poll_running(&mut self) {
        if self.snap.state != SupervisorState::Running {
            return;
        }
        let mut exited = false;
        let mut unhealthy = false;
        if let Some(live) = self.child.as_mut() {
            if !live.handle.leader_alive() {
                exited = true;
            } else {
                #[cfg(unix)]
                {
                    let mut buf = [0u8; 1024];
                    let read = if let Ok(control) = live.ensure_control() {
                        tokio::time::timeout(Duration::from_millis(1), control.read(&mut buf)).await
                    } else {
                        unhealthy = true;
                        Ok(Ok(0))
                    };
                    if !unhealthy {
                        match read {
                            Ok(Ok(0)) => {
                                if !live.parser.accepted() {
                                    unhealthy = true;
                                }
                            }
                            Ok(Ok(n)) => {
                                if live.parser.push(&buf[..n]).is_err() {
                                    unhealthy = true;
                                }
                            }
                            Ok(Err(_)) => unhealthy = true,
                            Err(_) => {}
                        }
                    }
                }
                #[cfg(windows)]
                {
                    while let Ok(chunk) = live.control_rx.try_recv() {
                        match chunk {
                            spawn::ControlChunk::Bytes(bytes) => {
                                if live.parser.push(&bytes).is_err() {
                                    unhealthy = true;
                                    break;
                                }
                            }
                            spawn::ControlChunk::Eof => {
                                if !live.parser.accepted() {
                                    unhealthy = true;
                                }
                                break;
                            }
                            spawn::ControlChunk::Error => {
                                unhealthy = true;
                                break;
                            }
                        }
                    }
                }
            }
        }
        if exited {
            self.on_child_exit().await;
        } else if unhealthy {
            self.control_unhealthy().await;
        }
    }

    async fn control_unhealthy(&mut self) {
        if self.shutting_down {
            return;
        }
        match self.teardown_child().await {
            Ok(report) => {
                self.fail_or_backoff(ErrorCode::RuntimeExitedInFlight, true, report.as_ref())
                    .await;
            }
            Err(_) => self.fail_closed_after_teardown(),
        }
    }

    async fn on_child_exit(&mut self) {
        let Ok(report) = self.teardown_child().await else {
            self.fail_closed_after_teardown();
            return;
        };
        if self.shutting_down {
            self.transition(
                SupervisorState::Stopped,
                ReadinessReason::Draining,
                None,
                None,
            );
            return;
        }
        self.fail_or_backoff(ErrorCode::RuntimeExitedInFlight, true, report.as_ref())
            .await;
    }

    pub(super) async fn fail_or_backoff(
        &mut self,
        code: ErrorCode,
        consume_budget: bool,
        report: Option<&OwnerCompletion>,
    ) {
        self.fail_pending_ensure_started();
        self.idle_since = None;
        let now = self.clock.now();
        let window = Duration::from_millis(self.config.restart_window_ms);
        if consume_budget {
            self.budget.record(now, window);
        }
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let (exit_code, signal) = report.map_or((None, None), |r| (r.exit_code(), r.signal()));
        self.snap.last_exit_startup_id = self.snap.startup_id;
        self.snap.last_exit = Some(SanitizedExit {
            code: exit_code,
            signal,
            retryable: consume_budget && !is_permanent(code),
            code_name: code.as_str().to_owned(),
        });
        if is_permanent(code) {
            self.permanent_fail(code);
            return;
        }
        if consume_budget && self.budget.exceeded(self.config.restart_budget) {
            self.permanent_fail(ErrorCode::RuntimeInvalid);
            self.snap.reason = ReadinessReason::RuntimeInvalid;
            self.publish();
            return;
        }
        let delay = backoff_delay(
            &self.config,
            self.consecutive_failures,
            self.jitter.as_ref(),
        );
        let next = now + delay;
        self.snap.next_retry_at = Some(next);
        self.transition(
            SupervisorState::BackingOff,
            ReadinessReason::RuntimeRestartBackoff,
            None,
            None,
        );
    }

    fn permanent_fail(&mut self, code: ErrorCode) {
        self.fail_pending_ensure_started();
        self.idle_since = None;
        let reason = match code {
            ErrorCode::ConfigCompileFailed | ErrorCode::ConfigInvalid => {
                ReadinessReason::ConfigInvalid
            }
            _ => ReadinessReason::RuntimeInvalid,
        };
        self.snap.next_retry_at = None;
        self.snap.pid = None;
        self.snap.pgid = None;
        self.transition(SupervisorState::Failed, reason, None, None);
    }

    async fn graceful_stop(&mut self) {
        self.fail_pending_ensure_started();
        self.idle_since = None;
        if self.snap.state == SupervisorState::Stopped {
            return;
        }
        if self.child.is_some() {
            self.transition(
                SupervisorState::Draining,
                ReadinessReason::Draining,
                self.snap.pid,
                self.snap.pgid,
            );
            let max_drain = Duration::from_millis(self.config.drain_timeout_ms);
            let _ = tokio::time::timeout(max_drain, self.drain.wait_idle()).await;
            self.transition(
                SupervisorState::Stopping,
                ReadinessReason::Draining,
                self.snap.pid,
                self.snap.pgid,
            );
        }
        match self.teardown_child().await {
            Ok(_) => self.transition(
                SupervisorState::Stopped,
                ReadinessReason::Draining,
                None,
                None,
            ),
            Err(_) => self.fail_closed_after_teardown(),
        }
    }

    fn persist_lease(&mut self, pgid: i32) -> Result<(), PlatformError> {
        let Some(path) = &self.lease_path else {
            return Ok(());
        };
        write_lease(path, pgid)?;
        self.lease_active = true;
        Ok(())
    }

    pub(super) async fn teardown_child(
        &mut self,
    ) -> Result<Option<OwnerCompletion>, PlatformError> {
        self.clear_generation_watchdog_state();
        let report = if let Some(live) = self.child.take() {
            let pid = live.pid();
            let pgid = live.pgid();
            let report = live
                .shutdown(
                    Duration::from_millis(self.config.shutdown_grace_ms),
                    Duration::from_millis(self.config.kill_timeout_ms),
                )
                .await;
            self.record_completion(report.clone());
            if pid != pgid {
                return Err(PlatformError::new(
                    ErrorCode::RuntimeInvalid,
                    "runtime child is not its process group leader",
                ));
            }
            wait_reaped(pid, Duration::from_secs(2))?;
            Some(report)
        } else {
            None
        };
        if report.is_none() && self.lease_active {
            return Err(PlatformError::new(
                ErrorCode::RuntimeInvalid,
                "active child lease cannot be cleared without a reap proof",
            ));
        }
        if self.lease_active {
            let path = self.lease_path.as_ref().ok_or_else(|| {
                PlatformError::new(
                    ErrorCode::RuntimeInvalid,
                    "active child lease path is missing",
                )
            })?;
            clear_lease(path)?;
            self.lease_active = false;
        }
        self.snap.pid = None;
        self.snap.pgid = None;
        self.snap.ingress_socket = None;
        self.snap.ingress_endpoint = None;
        Ok(report)
    }

    fn record_completion(&mut self, report: OwnerCompletion) {
        let diag = ProcessDiagnostics {
            stdout_tail: report.stdout.as_lossy_str(),
            stderr_tail: report.stderr.as_lossy_str(),
            exit_code: report.exit_code(),
            signal: report.signal(),
            reader_failed: report.reader_failed,
        };
        *self
            .diagnostics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(diag);
        self.last_report = Some(report);
    }

    async fn force_stop(&mut self) {
        self.fail_pending_ensure_started();
        self.idle_since = None;
        if self.recovery_failed {
            return;
        }
        if self.cancel_attempt().await.is_err() || self.teardown_child().await.is_err() {
            self.fail_closed_after_teardown();
            return;
        }
        if self.snap.state != SupervisorState::Stopped {
            self.transition(
                SupervisorState::Stopped,
                ReadinessReason::Draining,
                None,
                None,
            );
        }
    }

    fn transition(
        &mut self,
        state: SupervisorState,
        reason: ReadinessReason,
        pid: Option<i32>,
        pgid: Option<i32>,
    ) {
        self.snap.state = state;
        self.snap.reason = reason;
        self.snap.last_transition_at = self.clock.now();
        self.snap.pid = pid;
        self.snap.pgid = pgid;
        if !matches!(
            state,
            SupervisorState::Starting
                | SupervisorState::Running
                | SupervisorState::Draining
                | SupervisorState::Stopping
        ) {
            self.snap.pid = None;
            self.snap.pgid = None;
        }
        self.publish();
    }

    pub(super) fn publish(&self) {
        let _ = self.watch_tx.send(self.snap.clone());
    }
}

fn is_permanent(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::RuntimeInvalid
            | ErrorCode::ConfigCompileFailed
            | ErrorCode::ConfigInvalid
            | ErrorCode::PathInvalid
            | ErrorCode::CacheEntryCorrupt
            | ErrorCode::LimitInvalid
            | ErrorCode::SchemaTooNew
            | ErrorCode::MasterKeyMismatch
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn graceful_stop_skips_drain_sleep_without_live_child() {
        let dir = tempfile::TempDir::new().unwrap();
        let pkg = crate::materialize_embedded_runtime(dir.path()).unwrap();
        let lease_path = dir.path().join("verify.lease");
        let runtime = pkg
            .verify(Duration::from_secs(10), &Redactor::new(), &lease_path)
            .await
            .unwrap();
        let config = RuntimeConfig {
            drain_timeout_ms: 15_000,
            ..RuntimeConfig::default()
        };
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let digest = runtime.binary_sha256().to_owned();
        let initial = SupervisorSnapshot::initial(clock.now(), digest.clone());
        let (watch_tx, watch_rx) = watch::channel(initial);
        let mut actor = Actor {
            cmd_tx,
            runtime,
            compiler: Arc::new(FnCompiler(|_| {
                let fut: Pin<
                    Box<dyn Future<Output = Result<CompiledConfig, PlatformError>> + Send>,
                > = Box::pin(async {
                    Err(PlatformError::new(
                        ErrorCode::ConfigCompileFailed,
                        "unused compiler",
                    ))
                });
                fut
            })),
            config,
            clock: clock.clone(),
            jitter: Arc::new(OsJitter),
            cmd_rx,
            watch_tx,
            snap: SupervisorSnapshot {
                state: SupervisorState::Starting,
                reason: ReadinessReason::RuntimeStarting,
                ..SupervisorSnapshot::initial(clock.now(), digest)
            },
            child: None,
            in_flight: None,
            budget: RestartBudget::new(),
            consecutive_failures: 0,
            shutting_down: false,
            owners: OwnerRegistry::default(),
            drain: drain::DrainTracker::new(),
            pending_shutdown_acks: Vec::new(),
            diagnostics: Arc::new(std::sync::Mutex::new(None)),
            last_report: None,
            lease_path: None,
            host_extension_broker: None,
            lease_active: false,
            recovery_failed: false,
            external_services: Arc::from([]),
            directory_services: Arc::from([]),
            watchdog: Arc::new(std::sync::RwLock::new(WatchdogConfig::default())),
            probe_flight: None,
            probe_failures: 0,
            next_periodic_probe_at: None,
            pending_ensure_started: Vec::new(),
            idle_since: None,
            last_activity_seq: 0,
            #[cfg(windows)]
            active_mtls: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(windows)]
            preset_mtls: None,
        };
        let started = std::time::Instant::now();
        actor.handle(Command::BeginDrain).await;
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "graceful_stop without a live child slept {:?}",
            started.elapsed()
        );
        assert_eq!(watch_rx.borrow().state, SupervisorState::Stopped);
        assert_eq!(watch_rx.borrow().reason, ReadinessReason::Draining);
    }
}
