use super::*;
use open_compute_core::{CapabilityStatus, ProductKind};

#[test]
fn durable_object_capabilities_expose_configured_disk_reserves_in_bytes() {
    let mut config = PlatformConfig::local_test_config();
    config.durable_objects.disk_stop_writes_free_bytes = 3 << 30;
    config.durable_objects.disk_degraded_free_bytes = 11 << 30;
    let limits = limit_registry(&config);
    assert_eq!(
        limits["durable_objects.disk_stop_writes_free_bytes"],
        3 << 30
    );
    assert_eq!(limits["durable_objects.disk_degraded_free_bytes"], 11 << 30);
}

#[test]
fn worker_capabilities_expose_official_ceiling_and_effective_module_limit() {
    let mut config = PlatformConfig::local_test_config();
    let defaults = limit_registry(&config);
    assert_eq!(
        defaults["workers.official_max_total_module_bytes"],
        64 * 1024 * 1024
    );
    assert_eq!(defaults["workers.max_total_module_bytes"], 64 * 1024 * 1024);
    assert!(!defaults.contains_key("workers.max_bundle_bytes"));

    config.workers.max_total_module_bytes = 16 * 1024 * 1024;
    let lowered = limit_registry(&config);
    assert_eq!(
        lowered["workers.official_max_total_module_bytes"],
        64 * 1024 * 1024
    );
    assert_eq!(lowered["workers.max_total_module_bytes"], 16 * 1024 * 1024);
}

#[test]
fn browser_capabilities_expose_only_configured_numeric_limits() {
    use open_compute_core::{BrowserBackendConfig, BrowserConfig};
    let mut config = PlatformConfig::local_test_config();
    assert!(
        !limit_registry(&config)
            .keys()
            .any(|key| key.starts_with("browser."))
    );
    let expected = [
        ("max_sessions", 8),
        ("max_pending_acquires", 16),
        ("acquire_timeout_ms", 10_000),
        ("command_timeout_ms", 30_000),
        ("max_connections", 32),
        ("max_frontend_requests", 64),
        ("max_actions", 4),
        ("max_body_bytes", 1_048_576),
        ("max_download_bytes", 2_097_152),
        ("max_download_files", 12),
        ("max_result_bytes", 4_194_304),
        ("max_message_bytes", 524_288),
        ("max_queued_messages", 24),
        ("max_history_entries", 1000),
        ("history_retention_ms", 86_400_000),
    ];
    for backend in [
        BrowserBackendConfig::Cdp {
            url: "https://private-browser.example/json/version".into(),
            authorization: Some(open_compute_core::SecretReference {
                env: Some("PRIVATE_BROWSER_TOKEN".into()),
                file: None,
            }),
        },
        BrowserBackendConfig::Managed {
            executable: if cfg!(windows) {
                r"C:\private\runtime\chrome-headless-shell.exe".into()
            } else {
                "/private/runtime/chrome-headless-shell".into()
            },
            browser_idle_timeout_ms: 30_000,
            shutdown_grace_ms: 3_000,
        },
    ] {
        config.browser = Some(BrowserConfig {
            public_origin: None,
            max_sessions: 8,
            max_pending_acquires: 16,
            acquire_timeout_ms: 10_000,
            command_timeout_ms: 30_000,
            max_connections: 32,
            max_frontend_requests: 64,
            max_actions: 4,
            max_body_bytes: 1_048_576,
            max_download_bytes: 2_097_152,
            max_download_files: 12,
            max_result_bytes: 4_194_304,
            max_message_bytes: 524_288,
            max_queued_messages: 24,
            max_history_entries: 1000,
            history_retention_ms: 86_400_000,
            backend,
        });
        config.browser.as_ref().unwrap().validate().unwrap();
        let limits = limit_registry(&config);
        let browser: BTreeMap<_, _> = limits
            .into_iter()
            .filter(|(key, _)| key.starts_with("browser."))
            .collect();
        assert_eq!(
            browser,
            expected
                .into_iter()
                .map(|(key, value)| (format!("browser.{key}"), value))
                .collect()
        );
        let serialized = serde_json::to_string(&browser).unwrap();
        for private in [
            "private-browser",
            "PRIVATE_BROWSER_TOKEN",
            "/private/runtime",
            "backend",
        ] {
            assert!(!serialized.contains(private));
        }
    }
}

#[test]
fn snapshot_policy_covers_the_current_workflow_configuration() {
    let mut loaded = LoadedConfig {
        path: "/unused/policy.toml".into(),
        config: PlatformConfig::local_test_config(),
        env: crate::config_load::InstanceEnv::empty(),
    };
    let initial = platform_config_policy_sha256(&loaded).unwrap();
    loaded.config.workflows.max_steps = 512;
    assert_ne!(platform_config_policy_sha256(&loaded).unwrap(), initial);
    loaded.config.workflows = open_compute_core::WorkflowsConfig::default();
    assert_eq!(platform_config_policy_sha256(&loaded).unwrap(), initial);
    loaded.config.response_cache.max_object_bytes /= 2;
    assert_ne!(platform_config_policy_sha256(&loaded).unwrap(), initial);
    loaded.config.response_cache = open_compute_core::ResponseCacheConfig::default();
    loaded.config.images.max_concurrency = 3;
    assert_ne!(platform_config_policy_sha256(&loaded).unwrap(), initial);
    loaded.config.images = open_compute_core::ImagesConfig::default();
    assert_eq!(platform_config_policy_sha256(&loaded).unwrap(), initial);
    for change in [
        |config: &mut open_compute_core::WorkflowsConfig| config.max_parallel_steps = 2,
        |config: &mut open_compute_core::WorkflowsConfig| config.max_buffered_events = 64,
        |config: &mut open_compute_core::WorkflowsConfig| config.max_event_bytes = 1_048_576,
        |config: &mut open_compute_core::WorkflowsConfig| {
            config.default_retention.success_retention_ms = 3_600_000;
        },
        |config: &mut open_compute_core::WorkflowsConfig| {
            config.default_retention.error_retention_ms = 7_200_000;
        },
    ] {
        change(&mut loaded.config.workflows);
        loaded.config.validate().unwrap();
        assert_ne!(platform_config_policy_sha256(&loaded).unwrap(), initial);
        loaded.config.workflows = open_compute_core::WorkflowsConfig::default();
        assert_eq!(platform_config_policy_sha256(&loaded).unwrap(), initial);
    }
}

#[test]
fn workflow_capabilities_report_current_model_and_operator_limits() {
    let inventory: CapabilityInventoryV1 = serde_json::from_slice(include_bytes!(
        "../../../share/cloudflare-capabilities.json"
    ))
    .unwrap();
    assert!(inventory.management_api.validate());
    assert!(inventory.cf.validate());
    assert!(inventory.source.validate());
    for (name, product) in &inventory.products {
        assert!(product.validate(), "invalid product: {name}");
    }
    assert!(inventory.validate());
    let (source, products, management_api, workers_observability, cf) = product_registry().unwrap();
    assert!(!source.workers_types_version.is_empty());
    assert_eq!(source.ast_sha256.len(), 64);
    assert!(management_api.validate());
    assert!(workers_observability.validate());
    assert_eq!(workers_observability.script_tail_protocol, "trace-v1");
    assert!(cf.validate());
    for (name, product) in &products {
        if matches!(
            product.status,
            CapabilityStatus::Supported | CapabilityStatus::SupportedWithDeviation
        ) {
            assert_eq!(product.capability_version, Some(1));
        }
        if name == "dynamic_workers" {
            assert_eq!(product.kind, ProductKind::Target);
            assert_eq!(product.status, CapabilityStatus::SupportedWithDeviation);
            assert_eq!(product.capability_version, Some(1));
            assert_eq!(product.members.len(), 25);
            assert!(product.members.iter().any(|member| {
                member.symbol == "workerdResourceLimits"
                    && member.member == "cpuMs"
                    && member.status == CapabilityStatus::Supported
            }));
            assert!(product.members.iter().any(|member| {
                member.symbol == "workerdResourceLimits"
                    && member.member == "subRequests"
                    && member.status == CapabilityStatus::Supported
            }));
            let blocked: std::collections::BTreeSet<_> = product
                .members
                .iter()
                .filter(|member| member.status == CapabilityStatus::Blocked)
                .map(|member| {
                    assert!(member.compile_cases.is_empty());
                    assert!(member.runtime_cases.is_empty());
                    (member.symbol.as_str(), member.member.as_str())
                })
                .collect();
            assert_eq!(
                blocked,
                std::collections::BTreeSet::from([
                    ("WorkerLoaderWorkerCode", "allowExperimental"),
                    ("WorkerLoaderWorkerCode", "streamingTails"),
                ])
            );
        } else if inventory.products[name].kind == ProductKind::Target
            && inventory.products[name].status == CapabilityStatus::Blocked
        {
            assert_eq!(product.kind, ProductKind::Target);
            assert_eq!(product.status, CapabilityStatus::Blocked);
            assert_eq!(product.capability_version, None);
            assert!(!product.members.is_empty());
            assert!(
                product
                    .members
                    .iter()
                    .all(open_compute_core::CapabilityMemberV1::validate)
            );
            assert_eq!(product.members, inventory.products[name].members);
        } else if product.kind == ProductKind::Target {
            assert!(matches!(
                product.status,
                CapabilityStatus::Supported | CapabilityStatus::SupportedWithDeviation
            ));
            assert!(!product.members.is_empty());
            assert!(
                product
                    .members
                    .iter()
                    .all(open_compute_core::CapabilityMemberV1::validate)
            );
            assert!(
                product
                    .members
                    .iter()
                    .all(|member| member.status != CapabilityStatus::Blocked)
            );
        }
    }
    assert!(
        products["workflows"]
            .members
            .iter()
            .any(|member| { member.member == "waitForEvent" || member.member == "do" })
    );
    assert_eq!(
        products["cache_api"].deviations,
        ["OC-CACHE-001", "OC-CACHE-002"]
    );
    assert_eq!(products["images"].deviations, ["OC-IMAGES-001"]);
    assert_eq!(
        products["vectorize"].status,
        CapabilityStatus::SupportedWithDeviation
    );
    assert_eq!(products["vectorize"].deviations, ["OC-VECTORIZE-001"]);
    assert!(
        products["vectorize"]
            .members
            .iter()
            .any(|member| member.symbol == "Vectorize" && member.member == "queryById")
    );
    assert_eq!(
        products["ai"].deviations,
        ["OC-AI-MARKDOWN-001", "OC-AI-SEARCH-001"]
    );
    assert_eq!(
        products["service_bindings"].status,
        CapabilityStatus::SupportedWithDeviation
    );
    assert_eq!(
        products["websocket_hibernation"].status,
        CapabilityStatus::Supported
    );
    assert!(
        products["websocket_hibernation"]
            .members
            .iter()
            .any(|member| {
                member.symbol == "DurableObjectState" && member.member == "acceptWebSocket"
            })
    );
    assert!(
        products["d1"].members.iter().any(|member| {
            member.symbol == "D1DatabaseSession" && member.member == "getBookmark"
        })
    );
    assert!(
        products["queues"].members.iter().any(|member| {
            member.symbol == "QueueSendOptions" && member.member == "contentType"
        })
    );
    assert!(
        products["workflows"]
            .members
            .iter()
            .any(|member| { member.member == "createBatch" })
    );
    let mut loaded = LoadedConfig {
        path: "/unused/policy.toml".into(),
        config: PlatformConfig::local_test_config(),
        env: crate::config_load::InstanceEnv::empty(),
    };
    loaded.config.workflows.max_parallel_steps = 2;
    loaded.config.workflows.max_buffered_events = 8;
    loaded.config.workflows.max_event_bytes = 1_048_576;
    loaded.config.workflows.dispatch_timeout_ms = 90_000;
    loaded
        .config
        .workflows
        .default_retention
        .success_retention_ms = 3_600_000;
    loaded.config.workflows.default_retention.error_retention_ms = 7_200_000;
    let limits = limit_registry(&loaded.config);
    assert_eq!(
        limits["response_cache.max_object_bytes"],
        loaded.config.response_cache.max_object_bytes
    );
    assert_eq!(limits["images.max_input_bytes"], 20 * 1024 * 1024);
    for (name, expected) in [
        ("max_parallel_steps", 2),
        ("max_buffered_events", 8),
        ("max_event_bytes", 1_048_576),
        ("max_attempt_ms", 60_000),
        ("default_success_retention_ms", 3_600_000),
        ("default_error_retention_ms", 7_200_000),
    ] {
        assert_eq!(limits[&format!("workflows.{name}")], expected);
    }
}
