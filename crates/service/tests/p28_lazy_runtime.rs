//! Real-`ocd` and real-`workerd` end-to-end integration tests for P28.3 Lazy Runtime Startup
//! on Hybrid (dormant boot with zero workerd process, single-flight concurrent wake across
//! Worker fetch + Hybrid KV/D1 admin, idle shutdown returning to dormant + data preservation,
//! and deterministic 503 `RUNTIME_UNAVAILABLE` on first-request spawn failure without wedging).

#[cfg(unix)]
mod unix_lazy_runtime {
    use open_compute_core::config::{RuntimeConfig, WorkerStartupMode};
    use open_compute_core::{ErrorCode, InstanceId, Redactor, RequestId, SystemClock, WorkerId};
    use open_compute_runtime::{
        FnCompiler, OsJitter, SupervisorState, WorkerdSupervisor, WorkerdSupervisorOptions,
    };
    use open_compute_service::config_load::load_platform_config;
    use open_compute_service::instance_registry::{InstanceRegistry, ServiceScope};
    use open_compute_service::runtime_bridge::{DispatchTarget, WorkerdTransport};
    use open_compute_storage::PlatformStorage;
    use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HOST};
    use serde_json::Value;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant, SystemTime};

    struct ChildGuard {
        child: Child,
    }

    impl ChildGuard {
        fn pid(&self) -> u32 {
            self.child.id()
        }

        fn stop(mut self) {
            let pid = self.child.id();
            let _ = Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .status();
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if self.child.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if self.child.try_wait().ok().flatten().is_none() {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }

    fn write_private(path: &Path, content: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn child_pids(parent: u32) -> Vec<i32> {
        let out = Command::new("pgrep")
            .args(["-P", &parent.to_string()])
            .output()
            .expect("pgrep available on Linux");
        match out.status.code() {
            Some(0) => String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter_map(|line| line.trim().parse::<i32>().ok())
                .collect(),
            Some(1) => Vec::new(),
            other => panic!(
                "pgrep failed with {other:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            ),
        }
    }

    fn find_descriptor(ocd_root: &Path, instance_id: &str) -> PathBuf {
        ocd_root
            .join("run")
            .join(instance_id)
            .join("descriptor.json")
    }

    async fn wait_public_bind_and_ready(
        client: &reqwest::Client,
        ocd_root: &Path,
        instance_id: &str,
        child: &mut ChildGuard,
        stderr_path: &Path,
    ) -> (String, u16) {
        let descriptor_path = find_descriptor(ocd_root, instance_id);
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            assert!(
                child.child.try_wait().unwrap().is_none(),
                "ocd exited early: {}",
                fs::read_to_string(stderr_path).unwrap_or_default()
            );
            if let Ok(raw) = fs::read_to_string(&descriptor_path)
                && let Ok(desc) = serde_json::from_str::<Value>(&raw)
                && desc["readiness"].as_str() == Some("ready")
                && let Some(addr) = desc["public_listener"].as_str()
                && let Ok(resp) = client
                    .get(format!("http://{addr}/health/ready"))
                    .send()
                    .await
                && resp.status().is_success()
            {
                let port: u16 = addr.rsplit(':').next().unwrap().parse().unwrap();
                return (addr.to_owned(), port);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!(
            "timed out waiting for lazy ocd ready; descriptor={:?} stderr={}",
            fs::read_to_string(&descriptor_path).ok(),
            fs::read_to_string(stderr_path).unwrap_or_default()
        );
    }

    #[tokio::test]
    async fn lazy_runtime_boots_dormant_coalesces_first_requests_idles_and_preserves_data() {
        let temp = tempfile::Builder::new()
            .prefix("oc-p28-lazy-")
            .tempdir_in("/tmp")
            .expect("create /tmp tempdir");
        let data_dir = temp.path().join("data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let master_key = data_dir.join("keys").join("master.key");

        let admin_token_path = temp.path().join("admin.token");
        let deployer_token_path = temp.path().join("deployer.token");
        let read_only_token_path = temp.path().join("read-only.token");
        let admin_token = "p28-lazy-admin-token";
        let deployer_token = "p28-lazy-deployer-token";
        write_private(&admin_token_path, format!("{admin_token}\n").as_bytes());
        write_private(
            &deployer_token_path,
            format!("{deployer_token}\n").as_bytes(),
        );
        write_private(&read_only_token_path, b"p28-lazy-readonly-token\n");

        let config_path = temp.path().join("compute.toml");
        fs::write(
            &config_path,
            format!(
                r#"
[auth]
deployer_auth = {{ file = {deployer} }}
read_only_auth = {{ file = {read_only} }}

[data]
path = {data}
master_key_file = {key}

[storage]
backend = "local"

[runtime]
startup_timeout_ms = 20000
shutdown_grace_ms = 1000
drain_timeout_ms = 500
kill_timeout_ms = 1000
startup_mode = "lazy"
idle_shutdown_ms = 1200
"#,
                deployer =
                    serde_json::to_string(&deployer_token_path.display().to_string()).unwrap(),
                read_only =
                    serde_json::to_string(&read_only_token_path.display().to_string()).unwrap(),
                data = serde_json::to_string(&data_dir.display().to_string()).unwrap(),
                key = serde_json::to_string(&master_key.display().to_string()).unwrap(),
            ),
        )
        .unwrap();
        fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600)).unwrap();

        let home = temp.path().join("home");
        let ocd_root = home.join("test-ocd").join("user");
        fs::create_dir_all(&ocd_root).unwrap();
        let manifest = ocd_root.join("ocd.toml");
        write_private(
            &manifest,
            format!(
                "[server]\npublic_bind = \"127.0.0.1:0\"\nadmin_auth = {{ file = {} }}\n",
                serde_json::to_string(&admin_token_path.display().to_string()).unwrap()
            )
            .as_bytes(),
        );

        let loaded = load_platform_config(&config_path).unwrap();
        let storage = PlatformStorage::bootstrap(&loaded.config.data, &SystemClock).unwrap();
        let instance_id = storage.identity().instance_id.to_string();
        drop(storage);

        InstanceRegistry::with_roots(home.join("test-ocd").join("system"), ocd_root.clone())
            .register(&loaded.path, ServiceScope::User, SystemTime::now())
            .unwrap();

        let stderr_path = temp.path().join("ocd.stderr.log");
        let stderr_file = fs::File::create(&stderr_path).unwrap();
        let mut guard = ChildGuard {
            child: Command::new(env!("CARGO_BIN_EXE_ocd"))
                .arg("run")
                .env("HOME", &home)
                .env("XDG_STATE_HOME", temp.path().join("state"))
                .env("OPEN_COMPUTE_TEST_OCD_ROOT", home.join("test-ocd"))
                .stdout(Stdio::null())
                .stderr(Stdio::from(stderr_file))
                .spawn()
                .expect("spawn ocd run"),
        };

        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();

        // 1. Lazy boot reaches /health/ready == 200 with ZERO workerd child process running.
        let (addr, port) =
            wait_public_bind_and_ready(&client, &ocd_root, &instance_id, &mut guard, &stderr_path)
                .await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            child_pids(guard.pid()).is_empty(),
            "lazy startup must boot to ready with 0 workerd child processes, got {:?}",
            child_pids(guard.pid())
        );

        // 2. Deploy verified KV + D1 templates, seed KV & D1 data, then wait for idle_shutdown_ms
        // to cleanly tear down workerd back to Dormant.
        let api_base = format!("http://{addr}/client/v4/accounts/{instance_id}");
        for (tpl, op) in [("kv-counter", "op-lazy-kv"), ("d1-tasks", "op-lazy-d1")] {
            let payload =
                serde_json::to_vec(&serde_json::json!({ "template_id": tpl, "operation_id": op }))
                    .unwrap();
            let resp = client
                .post(format!("{api_base}/open-compute/deploy/execute"))
                .header(AUTHORIZATION, format!("Bearer {admin_token}"))
                .header(CONTENT_TYPE, "application/json")
                .body(payload)
                .send()
                .await
                .unwrap();
            let status = resp.status();
            let bytes = resp.bytes().await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(status, 200, "deploy {tpl} failed: {body}");
            assert_eq!(body["success"], true, "deploy {tpl} unsuccessful: {body}");
        }

        // Look up the created KV namespace ID and D1 database UUID.
        let kv_list_bytes = client
            .get(format!("{api_base}/storage/kv/namespaces"))
            .header(AUTHORIZATION, format!("Bearer {admin_token}"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let kv_list: Value = serde_json::from_slice(&kv_list_bytes).unwrap();
        let kv_ns_id = kv_list["result"][0]["id"]
            .as_str()
            .expect("kv namespace id")
            .to_owned();

        let d1_list_bytes = client
            .get(format!("{api_base}/d1/database"))
            .header(AUTHORIZATION, format!("Bearer {admin_token}"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let d1_list: Value = serde_json::from_slice(&d1_list_bytes).unwrap();
        let d1_db_id = d1_list["result"][0]["uuid"]
            .as_str()
            .expect("d1 database uuid")
            .to_owned();

        // Seed persistent KV value and D1 row while workerd is awake.
        let kv_put = client
            .put(format!(
                "{api_base}/storage/kv/namespaces/{kv_ns_id}/values/lazy-persist"
            ))
            .header(AUTHORIZATION, format!("Bearer {admin_token}"))
            .body("persisted-across-idle")
            .send()
            .await
            .unwrap();
        assert_eq!(kv_put.status(), 200);

        let d1_insert_body = serde_json::to_vec(&serde_json::json!({
            "sql": "INSERT INTO tasks (title) VALUES (?)",
            "params": ["survives-dormant"]
        }))
        .unwrap();
        let d1_insert = client
            .post(format!("{api_base}/d1/database/{d1_db_id}/query"))
            .header(AUTHORIZATION, format!("Bearer {admin_token}"))
            .header(CONTENT_TYPE, "application/json")
            .body(d1_insert_body)
            .send()
            .await
            .unwrap();
        assert_eq!(d1_insert.status(), 200);

        let pre_idle_kids = child_pids(guard.pid());
        assert_eq!(
            pre_idle_kids.len(),
            1,
            "expected exactly 1 live workerd process after deploy+seed, got {pre_idle_kids:?}"
        );
        let pre_idle_pid = pre_idle_kids[0];

        // Wait for idle_shutdown_ms (1200ms) -> child exits cleanly back to Dormant while /health/ready stays 200.
        let idle_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < idle_deadline {
            if child_pids(guard.pid()).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            child_pids(guard.pid()).is_empty(),
            "idle_shutdown_ms did not return workerd to Dormant; kids={:?}",
            child_pids(guard.pid())
        );
        let ready_while_dormant = client
            .get(format!("http://{addr}/health/ready"))
            .send()
            .await
            .unwrap();
        assert_eq!(ready_while_dormant.status(), 200);

        // 3. Fire concurrent first requests (Worker HTTP + Hybrid KV admin + Hybrid D1 admin)
        // against the Dormant instance and verify single-flight wake + preserved data.
        let worker_host = format!("kv-counter.{instance_id}.localhost:{port}");
        let worker_url = format!("http://{addr}/");
        let kv_get_url = format!("{api_base}/storage/kv/namespaces/{kv_ns_id}/values/lazy-persist");
        let d1_query_url = format!("{api_base}/d1/database/{d1_db_id}/query");
        let d1_select_body = serde_json::to_vec(&serde_json::json!({
            "sql": "SELECT title FROM tasks WHERE title = ?",
            "params": ["survives-dormant"]
        }))
        .unwrap();

        let (w1, w2, w3, kv_res, d1_res) = tokio::join!(
            client.get(&worker_url).header(HOST, &worker_host).send(),
            client.get(&worker_url).header(HOST, &worker_host).send(),
            client.get(&worker_url).header(HOST, &worker_host).send(),
            client
                .get(&kv_get_url)
                .header(AUTHORIZATION, format!("Bearer {admin_token}"))
                .send(),
            client
                .post(&d1_query_url)
                .header(AUTHORIZATION, format!("Bearer {admin_token}"))
                .header(CONTENT_TYPE, "application/json")
                .body(d1_select_body)
                .send(),
        );

        for resp in [w1.unwrap(), w2.unwrap(), w3.unwrap()] {
            assert_eq!(resp.status(), 200, "concurrent worker fetch must succeed");
        }
        let kv_resp = kv_res.unwrap();
        assert_eq!(
            kv_resp.status(),
            200,
            "concurrent KV admin GET must succeed"
        );
        assert_eq!(kv_resp.text().await.unwrap(), "persisted-across-idle");

        let d1_resp = d1_res.unwrap();
        assert_eq!(
            d1_resp.status(),
            200,
            "concurrent D1 admin query must succeed"
        );
        let d1_bytes = d1_resp.bytes().await.unwrap();
        let d1_json: Value = serde_json::from_slice(&d1_bytes).unwrap();
        assert_eq!(d1_json["success"], true);
        assert_eq!(
            d1_json["result"][0]["results"][0]["title"],
            "survives-dormant"
        );

        let woken_kids = child_pids(guard.pid());
        assert_eq!(
            woken_kids.len(),
            1,
            "concurrent first requests must coalesce onto exactly 1 workerd process, got {woken_kids:?}"
        );
        assert_ne!(
            woken_kids[0], pre_idle_pid,
            "woken workerd must be a fresh child process after idle shutdown"
        );

        guard.stop();
    }

    #[tokio::test]
    async fn lazy_first_request_spawn_failure_returns_503_runtime_unavailable_without_wedging() {
        let temp = tempfile::Builder::new()
            .prefix("oc-p28-fail-")
            .tempdir_in("/tmp")
            .expect("create /tmp tempdir");
        let pkg = open_compute_runtime::materialize_embedded_runtime(temp.path()).unwrap();
        let lease_path = temp.path().join("verify.lease");
        let runtime = pkg
            .verify(Duration::from_secs(10), &Redactor::new(), &lease_path)
            .await
            .unwrap();

        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_compiler = attempts.clone();
        let compiler = FnCompiler(move |_| {
            let attempts = attempts_for_compiler.clone();
            Box::pin(async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(open_compute_core::PlatformError::new(
                    ErrorCode::RuntimeExitedBeforeReady,
                    "simulated first-request spawn failure",
                ))
            })
                as std::pin::Pin<
                    Box<
                        dyn Future<
                                Output = Result<
                                    open_compute_runtime::CompiledConfig,
                                    open_compute_core::PlatformError,
                                >,
                            > + Send,
                    >,
                >
        });

        let supervisor = Arc::new(WorkerdSupervisor::new(
            WorkerdSupervisorOptions {
                runtime,
                compiler,
                config: RuntimeConfig {
                    startup_mode: WorkerStartupMode::Lazy,
                    restart_budget: 2,
                    restart_backoff_initial_ms: 20,
                    restart_backoff_max_ms: 40,
                    ..RuntimeConfig::default()
                },
                clock: Arc::new(SystemClock),
                jitter: Arc::new(OsJitter),
                lease_path: None,
            },
            Vec::new(),
            Vec::new(),
        ));
        supervisor.mark_dormant();

        // Wait for Dormant state with 0 spawn attempts.
        let mut rx = supervisor.subscribe();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if rx.borrow().state == SupervisorState::Dormant {
                    break;
                }
                rx.changed().await.unwrap();
            }
        })
        .await
        .expect("enter dormant");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 0);

        let transport = WorkerdTransport::new(Arc::new(Mutex::new(Some(supervisor.clone()))));
        let target = DispatchTarget {
            instance_id: InstanceId::generate(),
            worker_id: WorkerId::generate(),
            version_id: open_compute_core::VersionId::generate(),
            worker_code_sha256: "0".repeat(64),
            entrypoint: None,
            route_generation: 1,
            request_id: RequestId::generate(),
        };
        let req = axum::http::Request::builder()
            .uri("/")
            .body(axum::body::Body::empty())
            .unwrap();
        let err = transport
            .dispatch(target, req)
            .await
            .expect_err("first request must fail deterministically");
        assert_eq!(err.code(), ErrorCode::RuntimeUnavailable);
        assert_eq!(err.code().as_str(), "RUNTIME_UNAVAILABLE");

        // Supervisor transitions cleanly through BackingOff -> Failed (budget=2) without wedging.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if rx.borrow().state == SupervisorState::Failed {
                    break;
                }
                rx.changed().await.unwrap();
            }
        })
        .await
        .expect("supervisor reaches Failed after exhausting RestartBudget");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        supervisor.shutdown().await;
    }
}
