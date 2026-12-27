use super::*;

/// Process-local invocation authority backed by persisted deployment state.
#[derive(Clone)]
pub struct ServiceInvocationRegistry {
    storage: Arc<open_compute_storage::PlatformStorage>,
    pins: VersionPins,
    call_deadline: Duration,
    local_extensions: Arc<crate::local_extensions::LocalExtensionRegistry>,
    pub(super) inner: Arc<Mutex<Inner>>,
}

impl std::fmt::Debug for ServiceInvocationRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        formatter
            .debug_struct("ServiceInvocationRegistry")
            .field("roots", &inner.roots.len())
            .field("owners", &inner.owners.len())
            .field("operations", &inner.operations.len())
            .field("retentions", &inner.retentions.len())
            .finish()
    }
}

impl ServiceInvocationRegistry {
    /// Bind persistent authority to the one process-local version pin registry.
    #[must_use]
    pub fn new(storage: Arc<open_compute_storage::PlatformStorage>, pins: VersionPins) -> Self {
        Self {
            storage,
            pins,
            call_deadline: CALL_DEADLINE,
            local_extensions: Arc::new(crate::local_extensions::LocalExtensionRegistry::empty()),
            inner: Arc::new(Mutex::new(Inner::default())),
        }
    }

    pub(crate) fn with_local_extensions(
        mut self,
        local_extensions: Arc<crate::local_extensions::LocalExtensionRegistry>,
    ) -> Self {
        self.local_extensions = local_extensions;
        self
    }

    #[cfg(all(test, unix))]
    pub(super) fn with_deadline(
        storage: Arc<open_compute_storage::PlatformStorage>,
        pins: VersionPins,
        call_deadline: Duration,
    ) -> Self {
        Self {
            storage,
            pins,
            call_deadline,
            local_extensions: Arc::new(crate::local_extensions::LocalExtensionRegistry::empty()),
            inner: Arc::new(Mutex::new(Inner::default())),
        }
    }

    /// Reap expired invocation roots until the owning binding backend begins shutdown.
    pub(crate) async fn reap_deadlines_until_shutdown(
        &self,
        interval: Duration,
        shutdown: impl Future<Output = ()>,
    ) {
        let mut ticks = tokio::time::interval(interval);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                () = &mut shutdown => break,
                _ = ticks.tick() => self.reap_expired(),
            }
        }
    }

    /// Re-authorize, dynamically resolve, pin, and budget one Service call.
    pub fn resolve(
        &self,
        request: &ServiceResolveRequest,
    ) -> Result<ServiceAdmission, PlatformError> {
        let digest = parse_digest(&request.descriptor_sha256)?;
        let target = self.resolve_and_pin(request, &digest)?;
        let props = target
            .0
            .service
            .props_json
            .as_deref()
            .map(serde_json::from_slice)
            .transpose()
            .map_err(|_| denied())?;
        let verified_descriptor = ServiceDescriptor::new(
            target.0.service.binding_name.clone(),
            target.0.service.target.clone(),
            target.0.service.entrypoint.clone(),
            props.clone(),
        )
        .map_err(|_| denied())?;
        let canonical_props = verified_descriptor
            .props
            .as_ref()
            .map(serde_json::to_vec)
            .transpose()
            .map_err(|_| denied())?;
        if canonical_props != target.0.service.props_json
            || verified_descriptor.sha256().map_err(|_| denied())?
                != target.0.service.descriptor_sha256
        {
            return Err(denied());
        }
        let target_version_id = match &target.0.target {
            ResolvedServiceDestination::Worker { version_id, .. } => Some(*version_id),
            ResolvedServiceDestination::Extension { .. } => None,
        };
        let target_pin = target.1;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        let (root_id, caller_owner, caller_frame, depth, created_root) =
            match request.parent_frame.as_deref() {
                Some(parent) => {
                    let frame = inner.frames.get(parent).ok_or_else(denied)?;
                    let owner = inner.owners.get(&frame.owner).ok_or_else(denied)?;
                    if owner.version_id != Some(request.caller_version_id) {
                        return Err(denied());
                    }
                    (
                        frame.root.clone(),
                        frame.owner.clone(),
                        parent.to_owned(),
                        frame.depth.saturating_add(1),
                        false,
                    )
                }
                None => {
                    let caller_pin = self.pins.pin(request.caller_version_id)?;
                    let root_id = token();
                    let anchor_owner = token();
                    inner.owners.insert(
                        anchor_owner.clone(),
                        Owner {
                            root: root_id.clone(),
                            version_id: Some(request.caller_version_id),
                            _pin: Some(caller_pin),
                            operations: 0,
                            retentions: 0,
                            anchor: true,
                        },
                    );
                    inner.roots.insert(
                        root_id.clone(),
                        Root {
                            deadline: now + self.call_deadline,
                            total_calls: 0,
                            concurrent_calls: 0,
                            anchor_owner: anchor_owner.clone(),
                            closing: false,
                        },
                    );
                    let caller_frame = token();
                    inner.frames.insert(
                        caller_frame.clone(),
                        Frame {
                            root: root_id.clone(),
                            owner: anchor_owner.clone(),
                            depth: 0,
                        },
                    );
                    (root_id, anchor_owner, caller_frame, 1, true)
                }
            };
        admit_budget(&mut inner, &root_id, depth, now)?;
        let owner_id = token();
        let frame_id = token();
        let handle = token();
        inner.owners.insert(
            owner_id.clone(),
            Owner {
                root: root_id.clone(),
                version_id: target_version_id,
                _pin: target_pin,
                operations: 1,
                retentions: 0,
                anchor: false,
            },
        );
        inner.frames.insert(
            frame_id.clone(),
            Frame {
                root: root_id.clone(),
                owner: owner_id.clone(),
                depth,
            },
        );
        inner.operations.insert(
            handle.clone(),
            Operation {
                root: root_id.clone(),
                owner: owner_id,
                caller_owner,
                frame: frame_id.clone(),
                connect: request.operation == ServiceOperation::Connect,
                websocket_allowed: matches!(
                    request.operation,
                    ServiceOperation::DefaultFetch | ServiceOperation::NamedFetch
                ),
                websocket: websocket_handoff::WebSocketHandoffState::Ordinary,
            },
        );
        let target_payload = match self.target_payload(&target.0, props, &mut inner) {
            Ok(payload) => payload,
            Err(error) => {
                if created_root {
                    remove_root(&mut inner, &root_id);
                } else {
                    complete_operation(&mut inner, &handle);
                }
                return Err(error);
            }
        };
        let deadline_ms = remaining_ms(inner.roots.get(&root_id).ok_or_else(denied)?, now);
        Ok(ServiceAdmission {
            handle,
            frame: frame_id,
            caller_frame,
            deadline_ms,
            target: target_payload,
        })
    }

    /// Admit a method call on one retained native capability without re-resolving active.
    pub fn begin_capability(
        &self,
        request: &CapabilityBeginRequest,
    ) -> Result<CapabilityAdmission, PlatformError> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let retention = inner
            .retentions
            .get(&request.retention)
            .ok_or_else(denied)?;
        let root_id = retention.root.clone();
        let owner_id = retention.owner.clone();
        let caller_owner = match request.parent_frame.as_deref() {
            Some(parent) => {
                let frame = inner.frames.get(parent).ok_or_else(denied)?;
                if frame.root != root_id {
                    return Err(denied());
                }
                frame.owner.clone()
            }
            None => inner
                .roots
                .get(&root_id)
                .ok_or_else(denied)?
                .anchor_owner
                .clone(),
        };
        let parent_depth = request
            .parent_frame
            .as_deref()
            .and_then(|parent| inner.frames.get(parent).map(|frame| frame.depth))
            .unwrap_or(0);
        let depth = retention.depth.max(parent_depth).saturating_add(1);
        let now = Instant::now();
        admit_budget(&mut inner, &root_id, depth, now)?;
        let owner = inner.owners.get_mut(&owner_id).ok_or_else(denied)?;
        owner.operations = owner.operations.checked_add(1).ok_or_else(limit)?;
        let frame_id = token();
        let handle = token();
        inner.frames.insert(
            frame_id.clone(),
            Frame {
                root: root_id.clone(),
                owner: owner_id.clone(),
                depth,
            },
        );
        inner.operations.insert(
            handle.clone(),
            Operation {
                root: root_id.clone(),
                owner: owner_id.clone(),
                caller_owner,
                frame: frame_id.clone(),
                connect: false,
                websocket_allowed: false,
                websocket: websocket_handoff::WebSocketHandoffState::Ordinary,
            },
        );
        Ok(CapabilityAdmission {
            handle,
            frame: frame_id,
            deadline_ms: remaining_ms(inner.roots.get(&root_id).ok_or_else(denied)?, now),
        })
    }

    /// Retain the target or caller version for a returned/delegated capability.
    pub fn retain(&self, request: &ServiceRetainRequest) -> Result<String, PlatformError> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let operation = inner.operations.get(&request.handle).ok_or_else(denied)?;
        let owner_id = match request.owner {
            RetentionOwner::Target => operation.owner.clone(),
            RetentionOwner::Caller => operation.caller_owner.clone(),
        };
        let frame = inner.frames.get(&operation.frame).ok_or_else(denied)?;
        let root_id = operation.root.clone();
        let depth = frame.depth;
        let owner = inner.owners.get_mut(&owner_id).ok_or_else(denied)?;
        owner.retentions = owner.retentions.checked_add(1).ok_or_else(limit)?;
        let retention_id = token();
        inner.retentions.insert(
            retention_id.clone(),
            Retention {
                root: root_id,
                owner: owner_id,
                depth,
            },
        );
        Ok(retention_id)
    }

    /// Idempotently mark an operation result and all tracked background work drained.
    pub fn complete(&self, request: &ServiceReleaseRequest) -> Result<(), PlatformError> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        complete_operation(&mut inner, &request.handle);
        Ok(())
    }

    /// Atomically and idempotently finalize a native connect and close its root event.
    pub fn finalize_connect(
        &self,
        request: &ServiceConnectFinalizeRequest,
    ) -> Result<(), PlatformError> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(operation) = inner.operations.get(&request.handle) else {
            return Ok(());
        };
        if !operation.connect {
            return Err(denied());
        }
        let root_id = operation.root.clone();
        let root_frame = inner.frames.get(&request.caller_frame).ok_or_else(denied)?;
        let root = inner.roots.get(&root_id).ok_or_else(denied)?;
        if root_frame.root != root_id
            || root_frame.owner != root.anchor_owner
            || root_frame.depth != 0
        {
            return Err(denied());
        }
        inner.roots.get_mut(&root_id).ok_or_else(denied)?.closing = true;
        complete_operation(&mut inner, &request.handle);
        Ok(())
    }

    /// Idempotently release one final native capability reference group.
    pub fn release(&self, request: &ServiceReleaseRequest) -> Result<(), PlatformError> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(retention) = inner.retentions.remove(&request.handle) else {
            return Ok(());
        };
        if let Some(owner) = inner.owners.get_mut(&retention.owner) {
            owner.retentions = owner.retentions.saturating_sub(1);
        }
        reap(&mut inner, &retention.root, &retention.owner);
        Ok(())
    }

    /// Idempotently close a trusted root event after handlers, streams, and waitUntil drain.
    pub fn complete_root(&self, request: &ServiceRootCompleteRequest) -> Result<(), PlatformError> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(frame) = inner.frames.get(&request.frame) else {
            return Ok(());
        };
        let owner_id = frame.owner.clone();
        let root_id = frame.root.clone();
        let Some(root) = inner.roots.get(&root_id) else {
            return Ok(());
        };
        if root.anchor_owner != owner_id || frame.depth != 0 {
            return Err(denied());
        }
        if inner.owners.values().any(|owner| {
            owner.root == root_id && (!owner.anchor || owner.operations > 0 || owner.retentions > 0)
        }) {
            if let Some(root) = inner.roots.get_mut(&root_id) {
                root.closing = true;
            }
            return Ok(());
        }
        inner.roots.remove(&root_id);
        inner.owners.remove(&owner_id);
        inner.frames.retain(|_, value| value.root != root_id);
        Ok(())
    }

    /// Idempotently release the generation guard once a dispatch's `waitUntil` work completes.
    pub fn complete_dispatch(
        &self,
        request: &ServiceDispatchCompleteRequest,
    ) -> Result<(), PlatformError> {
        if Uuid::parse_str(&request.request_id).is_err() {
            return Err(denied());
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let remove = if let Some(pending) = inner.pending_dispatches.get_mut(&request.request_id) {
            pending.wait_until_done = true;
            pending.body_done
        } else {
            false
        };
        if remove {
            inner.pending_dispatches.remove(&request.request_id);
        }
        Ok(())
    }

    /// Track an in-flight HTTP dispatch's generation guard until body drain and `waitUntil` finish.
    ///
    /// Returns `Some(work_guard)` if the bounded map is full so the caller can fall back to
    /// body-scoped guarding without failing valid traffic.
    pub(crate) fn begin_dispatch(
        &self,
        request_id: String,
        startup_id: Option<open_compute_core::StartupId>,
        work_guard: open_compute_runtime::ActiveWorkGuard,
    ) -> Option<open_compute_runtime::ActiveWorkGuard> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.pending_dispatches.len() >= MAX_PENDING_DISPATCHES {
            return Some(work_guard);
        }
        inner.pending_dispatches.insert(
            request_id,
            PendingDispatch {
                _work_guard: work_guard,
                startup_id,
                deadline: None,
                body_done: false,
                wait_until_done: false,
            },
        );
        None
    }

    /// Reclaim a dispatch's `ActiveWorkGuard` without waiting for `waitUntil` completion.
    pub(crate) fn take_dispatch_guard(
        &self,
        request_id: &str,
    ) -> Option<open_compute_runtime::ActiveWorkGuard> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending_dispatches
            .remove(request_id)
            .map(|pending| pending._work_guard)
    }

    /// Mark the HTTP response body as finished; starts the bounded `waitUntil` deadline
    /// and drops the guard immediately if `waitUntil` is already done.
    pub(crate) fn finish_dispatch_body(&self, request_id: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let remove = if let Some(pending) = inner.pending_dispatches.get_mut(request_id) {
            pending.body_done = true;
            pending.deadline = Some(Instant::now() + self.call_deadline);
            pending.wait_until_done
        } else {
            false
        };
        if remove {
            inner.pending_dispatches.remove(request_id);
        }
    }

    /// Current process-local counts for tests and bounded diagnostics.
    #[must_use]
    pub fn counts(&self) -> (usize, usize, usize) {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            inner.roots.len(),
            inner.operations.len(),
            inner.retentions.len(),
        )
    }

    pub(super) fn reap_expired(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        let expired = inner
            .roots
            .iter()
            .filter(|(root_id, root)| {
                root.deadline <= now
                    && !inner.operations.values().any(|operation| {
                        operation.root == **root_id
                            && operation.websocket
                                == websocket_handoff::WebSocketHandoffState::Active
                    })
            })
            .map(|(root_id, _)| root_id.clone())
            .collect::<Vec<_>>();
        for root_id in expired {
            remove_root(&mut inner, &root_id);
        }
        inner
            .pending_dispatches
            .retain(|_, pending| !pending.body_done || pending.deadline.is_none_or(|d| d > now));
    }

    /// Drop every invocation, capability, frame, version pin, and pending dispatch belonging to
    /// `startup_id` after workerd exits, preserving dispatches owned by a newer replacement child.
    pub fn clear_after_child_exit(&self, startup_id: open_compute_core::StartupId) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let kept_dispatches = std::mem::take(&mut inner.pending_dispatches)
            .into_iter()
            .filter(|(_, pending)| pending.startup_id.is_some_and(|id| id != startup_id))
            .collect();
        *inner = Inner {
            pending_dispatches: kept_dispatches,
            ..Inner::default()
        };
    }

    fn target_payload(
        &self,
        target: &ResolvedServiceTarget,
        props: Option<serde_json::Value>,
        inner: &mut Inner,
    ) -> Result<ServiceTargetPayload, PlatformError> {
        match (&target.service.target, &target.target) {
            (
                open_compute_storage::services::ServiceTarget::Worker { worker_id },
                ResolvedServiceDestination::Worker {
                    version_id,
                    worker_code_sha256,
                    route_generation,
                    content_kind,
                    ..
                },
            ) => Ok(ServiceTargetPayload::Worker {
                loader_key: format!("{}/{worker_id}/{version_id}", target.instance_id),
                worker_code_sha256: hex::encode(worker_code_sha256),
                route_generation: *route_generation,
                content_kind: *content_kind,
                entrypoint: target.service.entrypoint.clone(),
                props,
            }),
            (
                open_compute_storage::services::ServiceTarget::Extension {
                    name,
                    policy_revision,
                },
                ResolvedServiceDestination::Extension {
                    name: resolved,
                    policy_revision: resolved_policy,
                },
            ) if name == resolved && policy_revision == resolved_policy => {
                if let Some(private_target) = self.local_extensions.private_http(
                    name,
                    target.instance_id,
                    target.caller_worker_id,
                    Some(target.service.version_id),
                    target.service.entrypoint.as_deref(),
                ) {
                    if private_target.policy_revision != *policy_revision {
                        return Err(denied());
                    }
                    let key = format!(
                        "private-http/{}/{}/{}",
                        target.caller_worker_id,
                        target.service.version_id,
                        target.service.binding_name,
                    );
                    let identity = match inner.private_http_session_by_binding.get(&key) {
                        Some(identity) => identity.clone(),
                        None => {
                            if inner.private_http_sessions.len() >= MAX_EXTENSION_SESSIONS {
                                return Err(limit());
                            }
                            let identity = token();
                            inner
                                .private_http_sessions
                                .insert(identity.clone(), name.clone());
                            inner
                                .private_http_session_by_binding
                                .insert(key, identity.clone());
                            identity
                        }
                    };
                    return Ok(ServiceTargetPayload::PrivateHttp {
                        session_identity: identity,
                    });
                }
                let extension = self.local_extensions.get(name).ok_or_else(|| {
                    PlatformError::new(
                        ErrorCode::ServiceTargetNotReady,
                        "local extension target is unavailable",
                    )
                })?;
                if extension.policy_revision != *policy_revision {
                    return Err(denied());
                }
                use base64::Engine as _;
                let loader_key = format!(
                    "extension/{name}/{}/{}/{}",
                    target.caller_worker_id, target.service.version_id, target.service.binding_name
                );
                let session_identity = match inner.extension_session_by_binding.get(&loader_key) {
                    Some(identity) => identity.clone(),
                    None => {
                        if inner.extension_sessions.len() >= MAX_EXTENSION_SESSIONS {
                            return Err(limit());
                        }
                        let identity = token();
                        inner
                            .extension_sessions
                            .insert(identity.clone(), ExtensionSession { name: name.clone() });
                        inner
                            .extension_session_by_binding
                            .insert(loader_key.clone(), identity.clone());
                        identity
                    }
                };
                Ok(ServiceTargetPayload::Extension {
                    loader_key,
                    main_module: extension.main_module.clone(),
                    module_base64: base64::engine::general_purpose::STANDARD
                        .encode(&extension.facade),
                    session_identity,
                    entrypoint: target.service.entrypoint.clone(),
                    props,
                })
            }
            _ => Err(denied()),
        }
    }

    /// Resolve one generation-scoped host-extension session without exposing its authority.
    pub(crate) fn extension_for_session(&self, identity: &str) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extension_sessions
            .get(identity)
            .map(|session| session.name.clone())
    }

    pub(crate) fn private_http_for_session(
        &self,
        identity: &str,
    ) -> Option<crate::local_extensions::PrivateHttpTarget> {
        let name = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .private_http_sessions
            .get(identity)
            .cloned()?;
        self.local_extensions.private_http_by_name(&name).cloned()
    }

    #[cfg(all(test, unix))]
    pub(crate) fn test_extension_session(&self, name: &str) -> String {
        let identity = token();
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extension_sessions
            .insert(identity.clone(), ExtensionSession { name: name.into() });
        identity
    }

    fn resolve_and_pin(
        &self,
        request: &ServiceResolveRequest,
        digest: &[u8; 32],
    ) -> Result<(ResolvedServiceTarget, Option<VersionPin>), PlatformError> {
        let repository = ServiceRepository::new(self.storage.db());
        for _ in 0..3 {
            let target =
                repository.resolve(request.caller_version_id, &request.binding_name, digest)?;
            match (request.operation, target.service.entrypoint.as_ref()) {
                (ServiceOperation::DefaultFetch, Some(_))
                | (ServiceOperation::NamedFetch, None) => return Err(denied()),
                (ServiceOperation::Rpc, _)
                | (ServiceOperation::Connect, _)
                | (ServiceOperation::DefaultFetch, None)
                | (ServiceOperation::NamedFetch, Some(_)) => {}
            }
            let ResolvedServiceDestination::Worker {
                version_id,
                deployment_id,
                content_kind,
                ..
            } = &target.target
            else {
                if let ResolvedServiceDestination::Extension {
                    name,
                    policy_revision,
                } = &target.target
                    && self.local_extensions.service_target(
                        name,
                        target.instance_id,
                        target.caller_worker_id,
                        Some(target.service.version_id),
                        target.service.entrypoint.as_deref(),
                    ) == Some(open_compute_storage::services::ServiceTarget::Extension {
                        name: name.clone(),
                        policy_revision: policy_revision.clone(),
                    })
                {
                    if self
                        .local_extensions
                        .private_http(
                            name,
                            target.instance_id,
                            target.caller_worker_id,
                            Some(target.service.version_id),
                            target.service.entrypoint.as_deref(),
                        )
                        .is_some()
                        && !matches!(
                            request.operation,
                            ServiceOperation::DefaultFetch | ServiceOperation::NamedFetch
                        )
                    {
                        return Err(denied());
                    }
                    return Ok((target, None));
                }
                return Err(PlatformError::new(
                    ErrorCode::ServiceTargetNotReady,
                    "local extension target is unavailable",
                ));
            };
            if request.operation != ServiceOperation::DefaultFetch
                && *content_kind
                    == open_compute_storage::worker_repository::VersionContentKind::AssetsOnly
            {
                return Err(PlatformError::new(
                    ErrorCode::ServiceEntrypointNotFound,
                    "Assets-only Service target has no RPC entrypoint",
                ));
            }
            let pin = self
                .pins
                .pin_deployment(*version_id, *deployment_id)
                .map_err(|_| {
                    PlatformError::new(
                        ErrorCode::ServiceTargetNotReady,
                        "Service target is fenced for deletion",
                    )
                })?;
            let confirmed =
                repository.resolve(request.caller_version_id, &request.binding_name, digest)?;
            if confirmed.target == target.target {
                return Ok((confirmed, Some(pin)));
            }
            drop(pin);
        }
        Err(PlatformError::new(
            ErrorCode::ServiceUnavailable,
            "Service target changed during admission",
        ))
    }
}
