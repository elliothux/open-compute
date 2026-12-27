use super::*;
use open_compute_core::DaemonServerConfig;

/// Required product/runtime components composed into [`HttpState`].
#[derive(Clone)]
pub(crate) struct HttpProducts {
    pub(crate) v4_instance_context: Arc<V4InstanceContext>,
    pub(crate) platform_storage: Arc<PlatformStorage>,
    pub(crate) worker_api: Arc<WorkerApiState>,
    pub(crate) kv_api: Arc<KvApiState>,
    pub(crate) r2_api: Arc<R2ApiState>,
    pub(crate) d1_api: Arc<D1ApiState>,
    pub(crate) artifact_api: Arc<ArtifactApiState>,
    pub(crate) queue_api: Arc<QueueApiState>,
    pub(crate) workflow_api: Arc<WorkflowApiState>,
    pub(crate) scheduler: Arc<SchedulerService>,
    pub(crate) cache_images_api: Arc<CacheImagesApiState>,
    pub(crate) search_api: Arc<SearchApiState>,
}

/// Shared HTTP transport state composed by the service root.
#[derive(Clone)]
pub struct HttpState {
    pub(super) platform: PlatformState,
    pub(super) listener: ListenerState,
    pub(super) auth: AuthState,
    pub(super) products: ProductState,
    pub(super) dashboard: DashboardState,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) test_runtime_restart: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    #[cfg(any(test, feature = "test-support"))]
    explicit_v4_context: bool,
    #[cfg(any(test, feature = "test-support"))]
    _test_root: Option<Arc<tempfile::TempDir>>,
}

#[derive(Clone)]
pub(super) struct PlatformState {
    pub(super) health: HealthCoordinator,
    pub(super) metrics: Arc<MetricsRegistry>,
    pub(super) metrics_enabled: bool,
    pub(super) capability_limits: Arc<BTreeMap<String, u64>>,
}

#[derive(Clone, Default)]
pub(super) struct ListenerState {
    pub(super) local_origin_port: Option<u16>,
    pub(super) control_origin_port: Option<u16>,
    pub(super) public_gateway_process: Option<(Arc<AtomicI32>, Arc<AtomicI32>)>,
    pub(super) external_hostnames: Arc<Vec<String>>,
    pub(super) external_listener_bound: Option<Arc<std::sync::atomic::AtomicBool>>,
}

#[derive(Clone, Default)]
pub(super) struct AuthState {
    pub(super) admin_secret: Option<Arc<SecretString>>,
    pub(super) deployer_secret: Option<Arc<SecretString>>,
    pub(super) read_only_secret: Option<Arc<SecretString>>,
}

#[derive(Clone)]
pub(super) struct ProductState {
    pub(super) v4_instance_context: Arc<V4InstanceContext>,
    pub(super) platform_storage: Arc<PlatformStorage>,
    pub(super) worker_api: Arc<WorkerApiState>,
    pub(super) kv_api: Arc<KvApiState>,
    pub(super) r2_api: Arc<R2ApiState>,
    pub(super) d1_api: Arc<D1ApiState>,
    pub(super) artifact_api: Arc<ArtifactApiState>,
    pub(super) queue_api: Arc<QueueApiState>,
    pub(super) workflow_api: Arc<WorkflowApiState>,
    pub(super) scheduler: Arc<SchedulerService>,
    pub(super) cache_images_api: Arc<CacheImagesApiState>,
    pub(super) search_api: Arc<SearchApiState>,
    pub(super) browser: Option<Arc<crate::browser::BrowserService>>,
    pub(super) containers: Option<Arc<crate::containers::ContainerService>>,
    pub(super) deploy_hook_limiter: Arc<crate::builds::DeployHookRateLimiter>,
}

impl ProductState {
    pub(super) fn from_required(products: HttpProducts) -> Self {
        Self {
            v4_instance_context: products.v4_instance_context,
            platform_storage: products.platform_storage,
            worker_api: products.worker_api,
            kv_api: products.kv_api,
            r2_api: products.r2_api,
            d1_api: products.d1_api,
            artifact_api: products.artifact_api,
            queue_api: products.queue_api,
            workflow_api: products.workflow_api,
            scheduler: products.scheduler,
            cache_images_api: products.cache_images_api,
            search_api: products.search_api,
            browser: None,
            containers: None,
            deploy_hook_limiter: Arc::new(crate::builds::DeployHookRateLimiter::default()),
        }
    }
}

#[derive(Clone)]
pub(super) struct DashboardState {
    pub(super) enabled: bool,
    pub(super) auth: Option<Arc<DashboardAuth>>,
}

impl std::fmt::Debug for HttpState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpState")
            .field("metrics_enabled", &self.platform.metrics_enabled)
            .field("dashboard_enabled", &self.dashboard.enabled)
            .field(
                "local_origin_available",
                &self.listener.local_origin_port.is_some(),
            )
            .field("admin_auth", &self.auth.admin_secret.is_some())
            .field("deployer_auth", &self.auth.deployer_secret.is_some())
            .field("read_only_auth", &self.auth.read_only_secret.is_some())
            .field("capability_limits", &self.platform.capability_limits.len())
            .field(
                "test_runtime_restart",
                &cfg!(any(test, feature = "test-support")),
            )
            .field("browser", &self.products.browser.is_some())
            .field("containers", &self.products.containers.is_some())
            .field("dashboard_auth", &self.dashboard.auth.is_some())
            .finish_non_exhaustive()
    }
}

impl HttpState {
    pub(crate) fn validate_composed(&self) -> Result<(), PlatformError> {
        let complete = self.auth.admin_secret.is_some()
            && self.auth.deployer_secret.is_some()
            && self.auth.read_only_secret.is_some()
            && (!self.dashboard.enabled || self.dashboard.auth.is_some());
        if complete {
            Ok(())
        } else {
            Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "HTTP composition is incomplete",
            ))
        }
    }

    /// Build fully composed production state with explicit daemon and instance `.env` overlays.
    pub(crate) fn new_with_env(
        health: HealthCoordinator,
        metrics: Arc<MetricsRegistry>,
        metrics_enabled: bool,
        dashboard_enabled: bool,
        server: &DaemonServerConfig,
        auth: &InstanceAuthConfig,
        daemon_env: &crate::config_load::InstanceEnv,
        instance_env: &crate::config_load::InstanceEnv,
        products: HttpProducts,
    ) -> Result<Self, PlatformError> {
        let (admin_secret, deployer_secret, read_only_secret) =
            resolve_distinct_auth(server, auth, daemon_env, instance_env)?;
        Ok(Self {
            platform: PlatformState {
                health,
                metrics,
                metrics_enabled,
                capability_limits: Arc::new(BTreeMap::new()),
            },
            listener: ListenerState::default(),
            auth: AuthState {
                admin_secret: Some(admin_secret),
                deployer_secret: Some(deployer_secret),
                read_only_secret: Some(read_only_secret),
            },
            products: ProductState::from_required(products),
            dashboard: DashboardState {
                enabled: dashboard_enabled,
                auth: None,
            },
            #[cfg(any(test, feature = "test-support"))]
            test_runtime_restart: None,
            #[cfg(any(test, feature = "test-support"))]
            explicit_v4_context: true,
            #[cfg(any(test, feature = "test-support"))]
            _test_root: None,
        })
    }

    /// Attach Dashboard one-time login and short browser session authority.
    #[must_use]
    pub fn with_dashboard_auth(mut self, auth: Arc<DashboardAuth>) -> Self {
        self.dashboard.auth = Some(auth);
        self
    }

    /// Borrow Dashboard auth when this process generation enabled it.
    #[must_use]
    pub(crate) fn dashboard_auth(&self) -> Option<&DashboardAuth> {
        self.dashboard.auth.as_deref()
    }

    /// Unified test helper composing all required product states backed by a temporary local root.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(
        health: HealthCoordinator,
        metrics: Arc<MetricsRegistry>,
        metrics_enabled: bool,
        admin_secret: Option<SecretString>,
    ) -> Self {
        let (products, temp) = test_builder::default_test_products(&metrics);
        Self {
            platform: PlatformState {
                health,
                metrics,
                metrics_enabled,
                capability_limits: Arc::new(BTreeMap::new()),
            },
            listener: ListenerState::default(),
            auth: AuthState {
                admin_secret: admin_secret.map(Arc::new),
                ..AuthState::default()
            },
            products,
            dashboard: DashboardState {
                enabled: false,
                auth: None,
            },
            test_runtime_restart: None,
            explicit_v4_context: false,
            _test_root: Some(temp),
        }
    }

    /// Test helper resolving real auth config files alongside unified default product states.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test_with_auth(
        health: HealthCoordinator,
        metrics: Arc<MetricsRegistry>,
        metrics_enabled: bool,
        dashboard_enabled: bool,
        server: &DaemonServerConfig,
        auth: &InstanceAuthConfig,
    ) -> Result<Self, PlatformError> {
        let empty = crate::config_load::InstanceEnv::empty();
        let (admin_secret, deployer_secret, read_only_secret) =
            resolve_distinct_auth(server, auth, &empty, &empty)?;
        let (products, temp) = test_builder::default_test_products(&metrics);
        Ok(Self {
            platform: PlatformState {
                health,
                metrics,
                metrics_enabled,
                capability_limits: Arc::new(BTreeMap::new()),
            },
            listener: ListenerState::default(),
            auth: AuthState {
                admin_secret: Some(admin_secret),
                deployer_secret: Some(deployer_secret),
                read_only_secret: Some(read_only_secret),
            },
            products,
            dashboard: DashboardState {
                enabled: dashboard_enabled,
                auth: None,
            },
            test_runtime_restart: None,
            explicit_v4_context: false,
            _test_root: Some(temp),
        })
    }

    /// Enable dashboard surface responses in tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_dashboard_enabled(mut self, enabled: bool) -> Self {
        self.dashboard.enabled = enabled;
        self
    }

    /// Publish the validated installation-local product limit registry.
    #[must_use]
    pub fn with_capability_limits(mut self, limits: BTreeMap<String, u64>) -> Self {
        self.platform.capability_limits = Arc::new(limits);
        self
    }

    /// Borrow the validated installation-local product limit registry.
    #[must_use]
    pub(crate) fn capability_limits(&self) -> &BTreeMap<String, u64> {
        &self.platform.capability_limits
    }

    /// Override the Worker control/data plane in tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_worker_api(mut self, worker_api: WorkerApiState) -> Self {
        self.products.worker_api = Arc::new(worker_api);
        self
    }

    /// Publish local Worker origins for an actually bound loopback listener.
    #[must_use]
    pub fn with_local_origin_addr(mut self, address: std::net::SocketAddr) -> Self {
        self.listener.local_origin_port = address.ip().is_loopback().then_some(address.port());
        self
    }

    /// Publish URLs only for the actually bound loopback control-plane listener.
    #[must_use]
    pub fn with_control_origin_addr(mut self, address: std::net::SocketAddr) -> Self {
        self.listener.control_origin_port = address.ip().is_loopback().then_some(address.port());
        self
    }

    pub(crate) const fn control_origin_port(&self) -> Option<u16> {
        self.listener.control_origin_port
    }

    /// Return the bound local-origin port when this listener is loopback-reachable.
    #[must_use]
    pub(crate) const fn local_origin_port(&self) -> Option<u16> {
        self.listener.local_origin_port
    }

    /// Bind the trusted child PID and separately qualified PID to public endpoint admission.
    #[must_use]
    pub fn with_public_gateway_process(
        mut self,
        child_pid: Arc<AtomicI32>,
        qualified_pid: Arc<AtomicI32>,
    ) -> Self {
        self.listener.public_gateway_process = Some((child_pid, qualified_pid));
        self
    }

    /// Publish only the currently running child after its TLS qualification succeeds.
    #[must_use]
    pub(crate) fn public_gateway_serving(&self) -> bool {
        self.listener
            .public_gateway_process
            .as_ref()
            .is_some_and(|(child_pid, qualified_pid)| {
                let child = child_pid.load(Ordering::Acquire);
                child > 0 && qualified_pid.load(Ordering::Acquire) == child
            })
    }

    /// Publish this instance's authorized external hostnames and the daemon flag that is set
    /// while the external ingress listener serves.
    #[must_use]
    pub fn with_external_ingress(
        mut self,
        hostnames: Vec<String>,
        listener_bound: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Self {
        self.listener.external_hostnames = Arc::new(hostnames);
        self.listener.external_listener_bound = listener_bound;
        self
    }

    /// Whether the operator authorized `hostname` for this instance.
    pub(crate) fn external_hostname_authorized(&self, hostname: &str) -> bool {
        self.listener
            .external_hostnames
            .iter()
            .any(|entry| entry == hostname)
    }

    /// Exact hostnames that the operator authorized for this instance.
    pub(crate) fn external_hostnames(&self) -> &[String] {
        &self.listener.external_hostnames
    }

    /// Whether the OCD side of the external ingress can serve `hostname` now.
    pub(crate) fn external_ingress_serves(&self, hostname: &str) -> bool {
        self.listener
            .external_listener_bound
            .as_ref()
            .is_some_and(|bound| bound.load(Ordering::Acquire))
            && self.external_hostname_authorized(hostname)
    }

    /// Attach a generic supervised-runtime restart hook to test-support builds.
    #[cfg(any(all(test, unix), feature = "test-support"))]
    #[must_use]
    pub(crate) fn with_test_runtime_restart(
        mut self,
        restart: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        self.test_runtime_restart = Some(restart);
        self
    }

    /// Borrow the composed Worker API state.
    #[must_use]
    pub(crate) const fn worker_api(&self) -> &Arc<WorkerApiState> {
        &self.products.worker_api
    }

    /// Override the KV control plane in tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_kv_api(mut self, kv_api: KvApiState) -> Self {
        self.products.kv_api = Arc::new(kv_api);
        self
    }

    /// Borrow the composed KV API state.
    #[must_use]
    pub(crate) const fn kv_api(&self) -> &Arc<KvApiState> {
        &self.products.kv_api
    }

    /// Override the R2 logical-bucket control plane in tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_r2_api(mut self, r2_api: R2ApiState) -> Self {
        self.products.r2_api = Arc::new(r2_api);
        self
    }

    /// Borrow the composed R2 control-plane state.
    #[must_use]
    pub(crate) const fn r2_api(&self) -> &Arc<R2ApiState> {
        &self.products.r2_api
    }

    /// Override the D1 control plane in tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_d1_api(mut self, d1_api: D1ApiState) -> Self {
        self.products.d1_api = Arc::new(d1_api);
        self
    }

    /// Borrow the composed D1 control-plane state.
    #[must_use]
    pub(crate) const fn d1_api(&self) -> &Arc<D1ApiState> {
        &self.products.d1_api
    }

    /// Override the Cloudflare Artifacts authority in tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_artifact_api(mut self, api: ArtifactApiState) -> Self {
        self.products.artifact_api = Arc::new(api);
        self
    }

    /// Borrow the composed Cloudflare Artifacts authority.
    #[must_use]
    pub(crate) const fn artifact_api(&self) -> &Arc<ArtifactApiState> {
        &self.products.artifact_api
    }

    /// Override the Queue catalog control plane in tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_queue_api(mut self, queue_api: QueueApiState) -> Self {
        self.products.queue_api = Arc::new(queue_api);
        self
    }

    /// Borrow the composed Queue control-plane state.
    #[must_use]
    pub(crate) const fn queue_api(&self) -> &Arc<QueueApiState> {
        &self.products.queue_api
    }

    /// Override the Workflow catalog control plane in tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_workflow_api(mut self, workflow_api: WorkflowApiState) -> Self {
        self.products.workflow_api = Arc::new(workflow_api);
        self
    }

    /// Borrow the composed Workflow control-plane state.
    #[must_use]
    pub(crate) const fn workflow_api(&self) -> &Arc<WorkflowApiState> {
        &self.products.workflow_api
    }

    /// Override the scheduler service in tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_scheduler(mut self, scheduler: Arc<SchedulerService>) -> Self {
        self.products.scheduler = scheduler;
        self
    }

    /// Borrow the composed scheduler service.
    #[must_use]
    pub(crate) const fn scheduler(&self) -> &Arc<SchedulerService> {
        &self.products.scheduler
    }

    /// Override the cache and Images operator authority in tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_cache_images_api(mut self, api: CacheImagesApiState) -> Self {
        self.products.cache_images_api = Arc::new(api);
        self
    }

    /// Borrow the composed cache and Images operator authority.
    #[must_use]
    pub(crate) const fn cache_images_api(&self) -> &Arc<CacheImagesApiState> {
        &self.products.cache_images_api
    }

    /// Borrow the fixed-series metrics registry from product control handlers.
    #[must_use]
    pub(crate) const fn metrics(&self) -> &Arc<MetricsRegistry> {
        &self.platform.metrics
    }

    /// Override Vectorize and AI Search operator lifecycle authority in tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_search_api(mut self, api: SearchApiState) -> Self {
        self.products.search_api = Arc::new(api);
        self
    }

    /// Borrow the composed Vectorize and AI Search authority.
    #[must_use]
    pub(crate) const fn search_api(&self) -> &Arc<SearchApiState> {
        &self.products.search_api
    }

    #[must_use]
    pub(crate) fn with_browser(
        mut self,
        browser: Option<Arc<crate::browser::BrowserService>>,
    ) -> Self {
        self.products.browser = browser;
        self
    }

    pub(crate) fn browser_service(&self) -> Option<&Arc<crate::browser::BrowserService>> {
        self.products.browser.as_ref()
    }

    pub(crate) fn with_containers(
        mut self,
        containers: Option<Arc<crate::containers::ContainerService>>,
    ) -> Self {
        self.products.containers = containers;
        self
    }

    pub(crate) fn container_service(&self) -> Option<&Arc<crate::containers::ContainerService>> {
        self.products.containers.as_ref()
    }

    /// Borrow the resolved admin capability without exposing its value.
    #[must_use]
    pub(crate) fn admin_secret(&self) -> Option<&SecretString> {
        self.auth.admin_secret.as_deref()
    }

    /// Borrow the resolved deployer capability without exposing its value.
    #[must_use]
    pub(crate) fn deployer_secret(&self) -> Option<&SecretString> {
        self.auth.deployer_secret.as_deref()
    }

    /// Borrow the resolved read-only capability without exposing its value.
    #[must_use]
    pub(crate) fn read_only_secret(&self) -> Option<&SecretString> {
        self.auth.read_only_secret.as_deref()
    }

    /// Attach three distinct v4 Bearer capabilities in crate-local tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_v4_tokens(
        mut self,
        deployer: SecretString,
        read_only: SecretString,
    ) -> Self {
        self.auth.deployer_secret = Some(Arc::new(deployer));
        self.auth.read_only_secret = Some(Arc::new(read_only));
        self
    }

    /// Attach the Cloudflare v4 view of one instance for focused tests.
    #[must_use]
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_v4_instance_context(mut self, authority: V4InstanceContext) -> Self {
        self.products.v4_instance_context = Arc::new(authority);
        self.explicit_v4_context = true;
        self
    }

    /// Borrow the Cloudflare v4 view of this instance.
    #[must_use]
    pub(crate) fn v4_instance_context(&self) -> &V4InstanceContext {
        &self.products.v4_instance_context
    }

    /// Override one instance's storage and Cloudflare v4 view in tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_platform_storage(mut self, storage: Arc<PlatformStorage>) -> Self {
        if !self.explicit_v4_context {
            self.products.v4_instance_context = Arc::new(V4InstanceContext::new(
                storage.identity().instance_id,
                storage.identity().created_at_ms,
            ));
        }
        self.products.platform_storage = storage;
        self
    }

    /// Borrow the one platform persistence authority.
    #[must_use]
    pub(crate) const fn platform_storage(&self) -> &Arc<PlatformStorage> {
        &self.products.platform_storage
    }

    /// Borrow the per-instance Deploy Hook sliding-window rate limiter.
    #[must_use]
    pub(crate) fn deploy_hook_limiter(&self) -> &crate::builds::DeployHookRateLimiter {
        &self.products.deploy_hook_limiter
    }
}

fn resolve_distinct_auth(
    server: &DaemonServerConfig,
    auth: &InstanceAuthConfig,
    daemon_env: &crate::config_load::InstanceEnv,
    instance_env: &crate::config_load::InstanceEnv,
) -> Result<(Arc<SecretString>, Arc<SecretString>, Arc<SecretString>), PlatformError> {
    let admin_secret = Arc::new(crate::auth::resolve_admin_auth_with_env(
        &server.admin_auth,
        daemon_env,
    )?);
    let deployer_secret = Arc::new(crate::auth::resolve_bearer_auth_with_env(
        &auth.deployer_auth,
        instance_env,
    )?);
    let read_only_secret = Arc::new(crate::auth::resolve_bearer_auth_with_env(
        &auth.read_only_auth,
        instance_env,
    )?);
    crate::operator_log::register_secret(&admin_secret);
    crate::operator_log::register_secret(&deployer_secret);
    crate::operator_log::register_secret(&read_only_secret);
    if admin_secret.expose() == deployer_secret.expose()
        || admin_secret.expose() == read_only_secret.expose()
        || deployer_secret.expose() == read_only_secret.expose()
    {
        return Err(PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "instance Bearer tokens must be distinct",
        ));
    }
    Ok((admin_secret, deployer_secret, read_only_secret))
}
