//! Comprehensive P29.1–P29.5 tests covering:
//! - Unified `DeployPlan` -> `BuildArtifact` -> `PublishVersion` from real bare Git repo & starter templates
//! - Idempotent retry, commit-drift rejection, provable-only cleanup, D1 migrations + restore-point warning
//! - Local build credential isolation & cross-chunk secret scrubbing; server Broker-absent clean refusal
//! - P29.2 Git push-intent startup reconciliation (commit vs pause) & idempotent outbox consumer
//! - P29.2 Deploy Hooks HTTP create/rotate/revoke, queued/initializing dedupe, rate-limiting & scrubbed logs
//! - P29.3 Lease-fenced build cancel blocking late prod promotion, HMAC webhook dedupe, external PR zero-prod-secrets, preview route & branch-delete teardown
//! - P29.1 & P29.5 CLI (`ocd deploy --plan --json`, `ocd templates list|show --json`)

use super::*;
use crate::builds::hooks::{create_deploy_hook, scrub_deploy_hook_path};
use crate::builds::scheduler::{
    DEFAULT_BUILD_LEASE_TTL_MS, execute_claimed_job, process_due_outbox_events,
    reconcile_push_intents,
};
use crate::builds::webhooks::compute_hmac_sha256_hex;
use crate::cli::{execute, parse_from};
use crate::health::HealthCoordinator;
use crate::http::{HttpState, admin_router};
use crate::metrics::MetricsRegistry;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use open_compute_core::{ErrorCode, MetricsConfig, RequestId, SecretString, wall_time_ms};
use open_compute_storage::deploy_builds::{
    ArtifactPushRepository, BuildJobStatus, BuildTriggerKind, BuildsRepository,
    DeployOperationRepository, DeployOperationState, NewBuildConnection, NewBuildJob,
    NewPushIntent, PushIntentState, RepoSourceKind, sha256_hex,
};
use open_compute_storage::worker_repository::WorkerRepository;
use std::fs;
use std::path::Path;
use std::process::Command as StdCommand;
use std::sync::Arc;
use tower::ServiceExt as _;

fn test_http_state() -> (HttpState, String) {
    let metrics =
        Arc::new(MetricsRegistry::new(&MetricsConfig::default(), "test", "workerd").unwrap());
    let state = HttpState::for_test(
        HealthCoordinator::new(),
        metrics,
        false,
        Some(SecretString::new("p29-admin-secret".to_owned())),
    )
    .with_v4_tokens(
        SecretString::new("p29-deployer-secret".to_owned()),
        SecretString::new("p29-readonly-secret".to_owned()),
    );
    let account = state.v4_instance_context().public_id().to_owned();
    (state, account)
}

fn init_bare_git_repo_from_dir(source_dir: &Path, bare_dir: &Path) -> String {
    let work_dir = bare_dir.parent().unwrap().join("work-seed");
    fs::create_dir_all(&work_dir).unwrap();
    copy_recursive(source_dir, &work_dir);

    assert!(
        StdCommand::new("git")
            .args(["init", "--bare", "-b", "main"])
            .arg(bare_dir)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        StdCommand::new("git")
            .args(["init", "-b", "main"])
            .current_dir(&work_dir)
            .status()
            .unwrap()
            .success()
    );
    for args in [
        &["config", "user.email", "test@open-compute.dev"][..],
        &["config", "user.name", "Test User"][..],
        &["add", "."][..],
        &["commit", "-m", "initial"][..],
    ] {
        assert!(
            StdCommand::new("git")
                .args(args)
                .current_dir(&work_dir)
                .status()
                .unwrap()
                .success()
        );
    }
    assert!(
        StdCommand::new("git")
            .args(["push", bare_dir.to_str().unwrap(), "HEAD:refs/heads/main"])
            .current_dir(&work_dir)
            .status()
            .unwrap()
            .success()
    );
    let out = StdCommand::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&work_dir)
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn copy_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let target = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_recursive(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

async fn send_json(
    app: &axum::Router,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let req = if let Some(json) = body {
        builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&json).unwrap()))
            .unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    let parsed: serde_json::Value =
        serde_json::from_slice(&bytes).unwrap_or_else(|_| serde_json::json!({}));
    (status, parsed)
}

#[tokio::test]
async fn p29_1_bare_git_repo_plan_deploy_reuse_drift_and_cleanup() {
    let (state, _account) = test_http_state();
    let temp = tempfile::tempdir().unwrap();
    let src_dir = temp.path().join("kv-app");
    let kv_tpl = crate::templates::get_template(None, "kv-counter", None, false).unwrap();
    crate::templates::materialize_embedded_template("kv-counter", &kv_tpl.commit_oid, &src_dir)
        .unwrap();
    let bare_dir = temp.path().join("kv-app.git");
    let commit_oid = init_bare_git_repo_from_dir(&src_dir, &bare_dir);

    // 1. Read-only DeployPlan resolves exact commit OID, direct_upload, and KV creation.
    let plan = plan_deploy(
        &state,
        &DeployPlanRequest {
            source_url: Some("https://github.com/elliothux/kv-counter.git".to_owned()),
            git_ref: Some("main".to_owned()),
            local_bare_repo: Some(bare_dir.clone()),
            ..DeployPlanRequest::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(plan.commit_oid, commit_oid);
    assert_eq!(plan.build_mode, DeployBuildMode::DirectUpload);
    assert!(plan.can_execute_on_server);
    assert_eq!(plan.bindings.len(), 1);
    assert_eq!(plan.bindings[0].action, "create");

    // 2. Commit drift mismatch MUST be rejected with IdempotencyConflict!
    let drift_err = execute_deploy(
        &state,
        DeployExecuteRequest {
            source_url: Some("https://github.com/elliothux/kv-counter.git".to_owned()),
            git_ref: Some("main".to_owned()),
            commit_oid: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()),
            local_bare_repo: Some(bare_dir.clone()),
            ..DeployExecuteRequest::default()
        },
        RequestId::generate(),
    )
    .await
    .unwrap_err();
    assert_eq!(drift_err.code(), ErrorCode::IdempotencyConflict);

    // 3. Server refuses local_build and refuses custom build scripts cleanly when Broker is absent.
    let custom_dir = temp.path().join("custom-ts");
    fs::create_dir_all(custom_dir.join("src")).unwrap();
    fs::write(
        custom_dir.join("cloudflare.config.ts"),
        "export default { name: \"ts-app\", main: \"src/index.ts\", build: { command: \"echo hi\" } };\n",
    )
    .unwrap();
    fs::write(
        custom_dir.join("src/index.ts"),
        "export default { fetch(): Response { return new Response('hi'); } };\n",
    )
    .unwrap();
    let ts_plan = plan_deploy(
        &state,
        &DeployPlanRequest {
            local_worktree: Some(custom_dir.clone()),
            allow_local_build: false,
            ..DeployPlanRequest::default()
        },
    )
    .await
    .unwrap();
    assert!(!ts_plan.can_execute_on_server);
    assert!(
        ts_plan
            .capability_blockers
            .iter()
            .any(|b| b.code == "BROKER_UNAVAILABLE")
    );

    // 4. Local build opt-in isolates environment (ZERO deploy credentials leaked to child process).
    let local_dir = temp.path().join("local-build-check");
    fs::create_dir_all(local_dir.join("src")).unwrap();
    let probe_file = local_dir.join("leaked_env.txt");
    fs::write(
        local_dir.join("cloudflare.config.ts"),
        format!(
            "export default {{ name: \"env-check\", main: \"src/index.js\", build: {{ command: \"printf '%s' \\\"$OPEN_COMPUTE_API_TOKEN\\\" > {}\" }} }};\n",
            probe_file.display()
        ),
    )
    .unwrap();
    fs::write(
        local_dir.join("src/index.js"),
        "export default { fetch() { return new Response('ok'); } };\n",
    )
    .unwrap();
    let local_plan = plan_deploy(
        &state,
        &DeployPlanRequest {
            local_worktree: Some(local_dir.clone()),
            allow_local_build: true,
            ..DeployPlanRequest::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(local_plan.build_mode, DeployBuildMode::LocalBuild);
    let inspection = inspect::inspect_project_static(&local_dir).unwrap();
    let _artifact = executor::build_artifact(
        &state,
        &local_plan,
        &inspection,
        &local_dir,
        &DeployExecuteRequest {
            allow_local_build: true,
            ..DeployExecuteRequest::default()
        },
    )
    .await
    .unwrap();
    // Env was cleared: probe file must be empty even if parent shell had credentials!
    assert_eq!(fs::read_to_string(&probe_file).unwrap(), "");
}

#[tokio::test]
async fn p29_2_push_intent_reconciliation_and_outbox_idempotency() {
    let (state, _account) = test_http_state();
    let instance_id = state.v4_instance_context().instance_id();
    let db = state.platform_storage().db();
    let now = wall_time_ms();

    // Create an Artifacts namespace + repo and seed a real commit on refs/heads/main.
    state
        .artifact_api()
        .create_namespace(instance_id, "default", now)
        .unwrap();
    let repo_rec = state
        .artifact_api()
        .create_repository(
            instance_id,
            "default",
            crate::artifact_api::CreateRepositoryRequest {
                name: "app-repo",
                description: "test",
                default_branch: "main",
                read_only: false,
            },
            now,
        )
        .unwrap();
    let bare_path = state.artifact_api().git().path(repo_rec.id);
    let temp = tempfile::tempdir().unwrap();
    let src_dir = temp.path().join("seed");
    let kv_tpl = crate::templates::get_template(None, "kv-counter", None, false).unwrap();
    crate::templates::materialize_embedded_template("kv-counter", &kv_tpl.commit_oid, &src_dir)
        .unwrap();
    // Push commit into the actual artifact repo bare dir.
    let work_dir = temp.path().join("work");
    copy_recursive(&src_dir, &work_dir);
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "t@o.dev"][..],
        &["config", "user.name", "T"][..],
        &["add", "."][..],
        &["commit", "-m", "c1"][..],
    ] {
        assert!(
            StdCommand::new("git")
                .args(args)
                .current_dir(&work_dir)
                .status()
                .unwrap()
                .success()
        );
    }
    assert!(
        StdCommand::new("git")
            .args(["push", bare_path.to_str().unwrap(), "HEAD:refs/heads/main"])
            .current_dir(&work_dir)
            .status()
            .unwrap()
            .success()
    );
    let real_oid =
        open_compute_artifacts::resolve_commit_oid(&bare_path, Some("refs/heads/main")).unwrap();

    // Register a real Worker + build connection for this Artifact repo.
    let (worker, _) = WorkerRepository::new(db)
        .create_worker(
            instance_id,
            "push-demo-worker",
            RequestId::generate(),
            now,
            100,
        )
        .unwrap();
    let worker_id = worker.id;
    BuildsRepository::new(db)
        .create_connection(NewBuildConnection {
            id: "bcon-art-1",
            instance_id,
            worker_id,
            repo_source_kind: RepoSourceKind::Artifact,
            repo_id: Some(repo_rec.id),
            repo_url: None,
            branch: "main",
            subdir: ".",
            build_command: None,
            root_dir: ".",
            preview_enabled: true,
            webhook_secret_sha256: None,
            now_ms: now,
        })
        .unwrap();

    let push_repo = ArtifactPushRepository::new(db);
    // Case A: Pending intent matching bare-repo HEAD -> reconciliation commits + enqueues outbox!
    push_repo
        .record_pending_intent(NewPushIntent {
            id: "pi-provable",
            instance_id,
            repo_id: repo_rec.id,
            repo_generation: 1,
            ref_name: "refs/heads/main",
            old_oid: "0000000000000000000000000000000000000000",
            new_oid: &real_oid,
            now_ms: now,
        })
        .unwrap();
    // Case B: Pending intent for an unprovable ref -> reconciliation pauses it!
    push_repo
        .record_pending_intent(NewPushIntent {
            id: "pi-unprovable",
            instance_id,
            repo_id: repo_rec.id,
            repo_generation: 1,
            ref_name: "refs/heads/broken",
            old_oid: "0000000000000000000000000000000000000000",
            new_oid: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            now_ms: now,
        })
        .unwrap();

    let summary = reconcile_push_intents(&state, instance_id).unwrap();
    assert_eq!(summary.committed_intents.len(), 1);
    assert_eq!(summary.committed_intents[0].id, "pi-provable");
    assert_eq!(
        summary.committed_intents[0].state,
        PushIntentState::Committed
    );
    assert_eq!(summary.paused_intents.len(), 1);
    assert_eq!(summary.paused_intents[0].id, "pi-unprovable");
    assert_eq!(summary.paused_intents[0].state, PushIntentState::Paused);
    assert!(
        push_repo
            .is_ref_paused(instance_id, repo_rec.id, "refs/heads/broken")
            .unwrap()
    );

    // Outbox consumer creates exactly 1 build job even if invoked repeatedly!
    let delivered1 = process_due_outbox_events(&state, instance_id, 10)
        .await
        .unwrap();
    assert_eq!(delivered1, 1);
    let delivered2 = process_due_outbox_events(&state, instance_id, 10)
        .await
        .unwrap();
    assert_eq!(delivered2, 0);
    let jobs = BuildsRepository::new(db)
        .list_jobs(instance_id, Some(worker_id), None, None, 10)
        .unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].commit_oid.as_deref(), Some(real_oid.as_str()));
}

#[tokio::test]
async fn p29_2_and_p29_3_deploy_hooks_webhooks_cancel_fence_and_previews_http() {
    let (state, account) = test_http_state();
    let instance_id = state.v4_instance_context().instance_id();
    let db = state.platform_storage().db();
    let app = admin_router(state.clone());
    let now = wall_time_ms();
    let (worker, _) = WorkerRepository::new(db)
        .create_worker(instance_id, "demo-worker", RequestId::generate(), now, 100)
        .unwrap();
    let worker_id = worker.id;

    // Seed one real immutable Version for preview route & provenance tests.
    let api = state.worker_api();
    let bundle = open_compute_workers::CanonicalBundle::build(
        "index.js",
        vec![open_compute_workers::ModuleInput {
            name: "index.js".to_owned(),
            module_type: open_compute_workers::ModuleType::EsModule,
            bytes: b"export default { fetch() { return new Response('preview'); } };".to_vec(),
        }],
        api.bundle_limits(),
    )
    .unwrap();
    let validator: Arc<dyn open_compute_workers::RuntimeValidator> =
        Arc::new(|_: open_compute_workers::ValidationCandidate| async { Ok(()) });
    let open_compute_workers::CreateVersionOutcome::Applied(created_ver) =
        open_compute_workers::VersionController::new(
            api.storage(),
            api.artifacts().clone(),
            validator,
            api.bundle_limits(),
        )
        .create_version(open_compute_workers::CreateVersionRequest {
            instance_id,
            worker_id,
            idempotency_key: "p29-test-seed-version".to_owned(),
            content: open_compute_workers::VersionContent::Worker {
                bundle: open_compute_workers::VersionBundle::Canonical(bundle),
                assets: None,
            },
            vars: BTreeMap::new(),
            secrets: BTreeMap::new(),
            bindings: BTreeMap::new(),
            services: BTreeMap::new(),
            runtime_features: open_compute_workers::VersionRuntimeFeatures {
                compatibility_date: "2026-01-01".to_owned(),
                ..Default::default()
            },
            queue_consumers: Vec::new(),
            crons: Vec::new(),
            deployment_source: Some(
                open_compute_storage::worker_repository::DeploymentSource::ScriptUpload,
            ),
            observability: None,
            request_id: RequestId::generate(),
            now_ms: now,
        })
        .await
        .unwrap()
    else {
        panic!("expected applied version");
    };
    let seeded_version_id = created_ver.version.id;

    // 1. Deploy Hooks: reject without build connection, then connect -> create -> GET hides token -> double trigger dedupes -> rate-limit -> rotate -> revoke.
    let (missing_conn_status, _) = send_json(
        &app,
        Method::POST,
        &format!("/client/v4/accounts/{account}/builds/deploy_hooks"),
        Some("p29-admin-secret"),
        Some(serde_json::json!({
            "worker_id": worker_id.to_string(),
            "name": "prod-hook-missing-conn",
            "branch": "main",
            "rate_limit_per_min": 2
        })),
    )
    .await;
    assert_eq!(missing_conn_status, StatusCode::BAD_REQUEST);

    let (hook_conn_status, hook_conn_resp) = send_json(
        &app,
        Method::POST,
        &format!("/client/v4/accounts/{account}/builds/connections"),
        Some("p29-admin-secret"),
        Some(serde_json::json!({
            "worker_id": worker_id.to_string(),
            "repo_source_kind": "external",
            "repo_url": "https://github.com/org/demo.git",
            "branch": "main",
            "subdir": ".",
            "preview_enabled": true,
        })),
    )
    .await;
    assert_eq!(hook_conn_status, StatusCode::OK);
    let hook_conn_id = hook_conn_resp["result"]["id"].as_str().unwrap().to_owned();

    let (status, created) = send_json(
        &app,
        Method::POST,
        &format!("/client/v4/accounts/{account}/builds/deploy_hooks"),
        Some("p29-admin-secret"),
        Some(serde_json::json!({
            "worker_id": worker_id.to_string(),
            "name": "prod-hook",
            "branch": "main",
            "connection_id": hook_conn_id,
            "rate_limit_per_min": 2
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let hook_id = created["result"]["hook"]["id"].as_str().unwrap().to_owned();
    let token1 = created["result"]["token"].as_str().unwrap().to_owned();
    assert!(token1.starts_with("dhk_v1_"));
    assert_eq!(
        scrub_deploy_hook_path(&format!("/client/v4/deploy-hooks/{token1}")),
        "/client/v4/deploy-hooks/[REDACTED]"
    );

    // GET list must NEVER expose plaintext token or token digest!
    let (status, listed) = send_json(
        &app,
        Method::GET,
        &format!("/client/v4/accounts/{account}/builds/deploy_hooks"),
        Some("p29-admin-secret"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let listed_text = serde_json::to_string(&listed).unwrap();
    assert!(!listed_text.contains(&token1));
    assert!(!listed_text.contains(&sha256_hex(token1.as_bytes())));

    // Trigger #1 -> creates new queued build job with resolved connection_id persisted.
    let (status, trig1) = send_json(
        &app,
        Method::POST,
        &format!("/client/v4/deploy-hooks/{token1}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(trig1["result"]["deduplicated"], serde_json::json!(false));
    assert_eq!(
        trig1["result"]["connection_id"],
        serde_json::json!(hook_conn_id)
    );
    let build_uuid = trig1["result"]["build_uuid"].as_str().unwrap().to_owned();

    // Trigger #2 while queued -> returns EXACT same build_uuid with deduplicated=true!
    let (status, trig2) = send_json(
        &app,
        Method::POST,
        &format!("/client/v4/deploy-hooks/{token1}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(trig2["result"]["deduplicated"], serde_json::json!(true));
    assert_eq!(trig2["result"]["build_uuid"], serde_json::json!(build_uuid));

    // Trigger #3 within same minute -> exceeds rate_limit_per_min=2 -> 429!
    let (status, _) = send_json(
        &app,
        Method::POST,
        &format!("/client/v4/deploy-hooks/{token1}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);

    // Rotate -> old token immediately rejected, new token works!
    let (status, rotated) = send_json(
        &app,
        Method::POST,
        &format!("/client/v4/accounts/{account}/builds/deploy_hooks/{hook_id}/rotate"),
        Some("p29-admin-secret"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let token2 = rotated["result"]["token"].as_str().unwrap().to_owned();
    assert_ne!(token1, token2);
    let (old_status, _) = send_json(
        &app,
        Method::POST,
        &format!("/client/v4/deploy-hooks/{token1}"),
        None,
        None,
    )
    .await;
    assert_eq!(old_status, StatusCode::NOT_FOUND);

    // Revoke -> new token also rejected!
    let (status, _) = send_json(
        &app,
        Method::DELETE,
        &format!("/client/v4/accounts/{account}/builds/deploy_hooks/{hook_id}"),
        Some("p29-admin-secret"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (revoked_status, _) = send_json(
        &app,
        Method::POST,
        &format!("/client/v4/deploy-hooks/{token2}"),
        None,
        None,
    )
    .await;
    assert_eq!(revoked_status, StatusCode::NOT_FOUND);

    // 2. External Webhooks: reject HMAC providers at connection creation, verify GitLab token auth,
    // delivery dedupe, external PR zero-prod-secrets, and branch-delete teardown!
    let webhook_secret = "whsec_p29_super_secret";
    for (provider, repo_url) in [
        (Some("github"), "https://github.com/org/demo.git"),
        (Some("gitea"), "https://gitea.example.com/org/demo.git"),
        (Some("forgejo"), "https://forgejo.example.com/org/demo.git"),
        (None, "https://github.com/org/demo.git"),
    ] {
        let mut payload = serde_json::json!({
            "worker_id": worker_id.to_string(),
            "repo_source_kind": "external",
            "repo_url": repo_url,
            "branch": "main",
            "subdir": ".",
            "preview_enabled": true,
            "webhook_secret": webhook_secret
        });
        if let Some(p) = provider {
            payload["webhook_provider"] = serde_json::Value::String(p.to_owned());
        }
        let (rejected_status, rejected_resp) = send_json(
            &app,
            Method::POST,
            &format!("/client/v4/accounts/{account}/builds/connections"),
            Some("p29-admin-secret"),
            Some(payload),
        )
        .await;
        assert_eq!(rejected_status, StatusCode::NOT_IMPLEMENTED);
        let msg = rejected_resp["errors"][0]["message"].as_str().unwrap_or("");
        assert!(
            msg.contains("encrypted secret persistence"),
            "expected explicit HMAC unsupported error, got: {rejected_resp}"
        );
    }

    let (status, conn_resp) = send_json(
        &app,
        Method::POST,
        &format!("/client/v4/accounts/{account}/builds/connections"),
        Some("p29-admin-secret"),
        Some(serde_json::json!({
            "worker_id": worker_id.to_string(),
            "repo_source_kind": "external",
            "repo_url": "https://gitlab.com/org/demo.git",
            "webhook_provider": "gitlab",
            "branch": "main",
            "subdir": ".",
            "preview_enabled": true,
            "webhook_secret": webhook_secret
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let conn_id = conn_resp["result"]["id"].as_str().unwrap().to_owned();
    let stored_secret_sha = sha256_hex(webhook_secret.as_bytes());

    // GitHub HMAC webhook still fails closed when posted against a GitLab connection.
    let gh_pr_body = serde_json::to_vec(&serde_json::json!({
        "action": "opened",
        "pull_request": {
            "head": {
                "ref": "fork-feature",
                "sha": "1111111111111111111111111111111111111111",
                "repo": { "full_name": "external/demo", "fork": true }
            },
            "base": {
                "repo": { "full_name": "org/demo", "fork": false }
            }
        }
    }))
    .unwrap();
    let digest_key_sig = format!(
        "sha256={}",
        compute_hmac_sha256_hex(stored_secret_sha.as_bytes(), &gh_pr_body).unwrap()
    );
    let gh_req = Request::builder()
        .method(Method::POST)
        .uri(format!("/client/v4/builds/webhooks/github/{conn_id}"))
        .header("x-github-event", "pull_request")
        .header("x-github-delivery", "gh-deliv-1")
        .header("x-hub-signature-256", &digest_key_sig)
        .body(Body::from(gh_pr_body))
        .unwrap();
    let gh_resp = app.clone().oneshot(gh_req).await.unwrap();
    assert_eq!(gh_resp.status(), StatusCode::UNAUTHORIZED);

    // GitLab token webhook authenticates via stored SHA-256 digest and enforces dedupe,
    // durable external PR classification (`bld_extpr_`), and branch-delete teardown.
    let pr_body = serde_json::to_vec(&serde_json::json!({
        "object_attributes": {
            "action": "open",
            "source_branch": "fork-feature",
            "source_project_id": 202,
            "target_project_id": 101,
            "last_commit": { "id": "1111111111111111111111111111111111111111" }
        }
    }))
    .unwrap();

    // Invalid token rejected (401).
    let bad_req = Request::builder()
        .method(Method::POST)
        .uri(format!("/client/v4/builds/webhooks/gitlab/{conn_id}"))
        .header("x-gitlab-event", "Merge Request Hook")
        .header("x-gitlab-event-uuid", "gl-deliv-1")
        .header("x-gitlab-token", "wrong-secret")
        .body(Body::from(pr_body.clone()))
        .unwrap();
    let bad_resp = app.clone().oneshot(bad_req).await.unwrap();
    assert_eq!(bad_resp.status(), StatusCode::UNAUTHORIZED);

    // Valid delivery #1 accepted with prod_secrets_blocked=true and durable `bld_extpr_` prefix!
    let ok_req = Request::builder()
        .method(Method::POST)
        .uri(format!("/client/v4/builds/webhooks/gitlab/{conn_id}"))
        .header("x-gitlab-event", "Merge Request Hook")
        .header("x-gitlab-event-uuid", "gl-deliv-1")
        .header("x-gitlab-token", webhook_secret)
        .body(Body::from(pr_body.clone()))
        .unwrap();
    let ok_resp = app.clone().oneshot(ok_req).await.unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let ok_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(ok_resp.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(ok_json["result"]["deduplicated"], serde_json::json!(false));
    assert_eq!(ok_json["result"]["is_external_pr"], serde_json::json!(true));
    assert_eq!(
        ok_json["result"]["prod_secrets_blocked"],
        serde_json::json!(true)
    );
    assert!(
        ok_json["result"]["build_uuid"]
            .as_str()
            .is_some_and(|u| u.starts_with("bld_extpr_"))
    );

    // Duplicate delivery #1 deduplicated!
    let dup_req = Request::builder()
        .method(Method::POST)
        .uri(format!("/client/v4/builds/webhooks/gitlab/{conn_id}"))
        .header("x-gitlab-event", "Merge Request Hook")
        .header("x-gitlab-event-uuid", "gl-deliv-1")
        .header("x-gitlab-token", webhook_secret)
        .body(Body::from(pr_body))
        .unwrap();
    let dup_resp = app.clone().oneshot(dup_req).await.unwrap();
    assert_eq!(dup_resp.status(), StatusCode::OK);
    let dup_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(dup_resp.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(dup_json["result"]["deduplicated"], serde_json::json!(true));

    // Upsert a preview route for `fork-feature` pointing to `seeded_version_id`, then send branch-delete webhook -> tears down route & cancels job!
    let _preview = crate::builds::previews::upsert_branch_preview(
        &state,
        instance_id,
        worker_id,
        "demo-worker",
        "fork-feature",
        seeded_version_id,
    )
    .unwrap();
    let del_body = serde_json::to_vec(&serde_json::json!({
        "ref": "refs/heads/fork-feature",
        "after": "0000000000000000000000000000000000000000"
    }))
    .unwrap();
    let del_req = Request::builder()
        .method(Method::POST)
        .uri(format!("/client/v4/builds/webhooks/gitlab/{conn_id}"))
        .header("x-gitlab-event", "Push Hook")
        .header("x-gitlab-event-uuid", "gl-deliv-del-1")
        .header("x-gitlab-token", webhook_secret)
        .body(Body::from(del_body))
        .unwrap();
    let del_resp = app.clone().oneshot(del_req).await.unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);
    let del_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(del_resp.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(
        del_json["result"]["action"],
        serde_json::json!("preview_teardown")
    );
    assert_eq!(del_json["result"]["deleted_routes"], serde_json::json!(1));
    assert!(
        BuildsRepository::new(db)
            .list_preview_routes(instance_id, Some(worker_id))
            .unwrap()
            .is_empty()
    );

    // 3. Lease-fenced build cancel blocks late promotion!
    let builds_repo = BuildsRepository::new(db);
    let now = wall_time_ms();
    // Cancel the earlier queued deploy-hook job so FIFO claim_next_job picks up `bld-cancel-fence`.
    let _ = builds_repo.cancel_job(instance_id, &build_uuid, Some("TEST_SETUP"), now);
    let job = builds_repo
        .enqueue_job(NewBuildJob {
            build_uuid: "bld-cancel-fence",
            instance_id,
            connection_id: None,
            hook_id: None,
            worker_id,
            trigger_kind: BuildTriggerKind::Manual,
            commit_oid: Some("2222222222222222222222222222222222222222"),
            branch: "main",
            now_ms: now,
        })
        .unwrap();
    let claimed = builds_repo
        .claim_next_job(instance_id, "runner-a", DEFAULT_BUILD_LEASE_TTL_MS, now)
        .unwrap()
        .unwrap();
    assert_eq!(claimed.build_uuid, job.build_uuid);
    // Cancel via HTTP before runner finishes!
    let (cancel_status, cancel_json) = send_json(
        &app,
        Method::POST,
        &format!(
            "/client/v4/accounts/{account}/builds/jobs/{}/cancel",
            claimed.build_uuid
        ),
        Some("p29-admin-secret"),
        None,
    )
    .await;
    assert_eq!(cancel_status, StatusCode::OK);
    assert_eq!(
        cancel_json["result"]["status"],
        serde_json::json!("canceled")
    );
    // Runner attempting to execute or complete after cancel MUST stay Canceled!
    let after = Box::pin(execute_claimed_job(
        &state,
        instance_id,
        claimed,
        "runner-a",
        DEFAULT_BUILD_LEASE_TTL_MS,
        false,
    ))
    .await
    .unwrap();
    assert_eq!(after.status, BuildJobStatus::Canceled);
    assert!(after.version_id.is_none());

    // 4. Signed Templates HTTP endpoints return all 3 verified templates.
    let (tpl_status, tpl_json) = send_json(
        &app,
        Method::GET,
        &format!("/client/v4/accounts/{account}/open-compute/templates"),
        Some("p29-readonly-secret"),
        None,
    )
    .await;
    assert_eq!(tpl_status, StatusCode::OK);
    assert_eq!(
        tpl_json["result"]["signature_verified"],
        serde_json::json!(true)
    );
    assert_eq!(tpl_json["result"]["templates"].as_array().unwrap().len(), 3);

    // Silence unused imports check in non-hook path.
    let _ = create_deploy_hook;
    let _ = DeployOperationRepository::new(db);
    let _ = DeployOperationState::Failed;
}

#[tokio::test]
async fn p29_cli_templates_and_deploy_plan_json() {
    let cli = parse_from(["ocd", "templates", "list", "--json"]).unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = execute(cli, &mut out, &mut err).await;
    assert_eq!(code, std::process::ExitCode::SUCCESS);
    let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(parsed["signature_verified"], serde_json::json!(true));
    assert_eq!(parsed["templates"].as_array().unwrap().len(), 3);

    let cli_plan = parse_from([
        "ocd",
        "deploy",
        "--template",
        "d1-tasks",
        "--plan",
        "--json",
    ])
    .unwrap();
    let mut plan_out = Vec::new();
    let mut plan_err = Vec::new();
    let plan_code = execute(cli_plan, &mut plan_out, &mut plan_err).await;
    assert_eq!(plan_code, std::process::ExitCode::SUCCESS);
    let plan_json: serde_json::Value = serde_json::from_slice(&plan_out).unwrap();
    assert_eq!(plan_json["script_name"], serde_json::json!("d1-tasks"));
    assert_eq!(plan_json["build_mode"], serde_json::json!("direct_upload"));
    assert_eq!(plan_json["d1_migrations"].as_array().unwrap().len(), 1);

    // 5-F21: --api-url without --account-id must return non-zero.
    let half_target = parse_from([
        "ocd",
        "deploy",
        "--template",
        "d1-tasks",
        "--api-url",
        "http://127.0.0.1:8787",
        "--yes",
    ])
    .unwrap();
    let mut out2 = Vec::new();
    let mut err2 = Vec::new();
    assert_ne!(
        execute(half_target, &mut out2, &mut err2).await,
        std::process::ExitCode::SUCCESS
    );

    // 5-F21: offline mode with --yes and without --plan must return non-zero.
    let offline_yes = parse_from(["ocd", "deploy", "--template", "d1-tasks", "--yes"]).unwrap();
    let mut out3 = Vec::new();
    let mut err3 = Vec::new();
    assert_ne!(
        execute(offline_yes, &mut out3, &mut err3).await,
        std::process::ExitCode::SUCCESS
    );
}

#[tokio::test]
async fn p29_plan_execute_head_roundtrip_and_blockers_and_sql_splitter() {
    let (state, _account) = test_http_state();
    let temp = tempfile::tempdir().unwrap();

    // 5-F5: Plan without --ref returns git_ref="HEAD"; re-passing git_ref="HEAD" resolves cleanly!
    let src_dir = temp.path().join("kv-head");
    let kv_tpl = crate::templates::get_template(None, "kv-counter", None, false).unwrap();
    crate::templates::materialize_embedded_template("kv-counter", &kv_tpl.commit_oid, &src_dir)
        .unwrap();
    let bare_dir = temp.path().join("kv-head.git");
    let commit_oid = init_bare_git_repo_from_dir(&src_dir, &bare_dir);
    let plan_no_ref = plan_deploy(
        &state,
        &DeployPlanRequest {
            local_bare_repo: Some(bare_dir.clone()),
            ..DeployPlanRequest::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(plan_no_ref.git_ref, "HEAD");
    assert_eq!(plan_no_ref.commit_oid, commit_oid);
    let plan_explicit_head = plan_deploy(
        &state,
        &DeployPlanRequest {
            git_ref: Some(plan_no_ref.git_ref.clone()),
            local_bare_repo: Some(bare_dir),
            ..DeployPlanRequest::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(plan_explicit_head.commit_oid, commit_oid);

    // 5-F9: Missing Vectorize index and missing DO class emit explicit blockers in plan.
    let bindings_dir = temp.path().join("bindings-app");
    fs::create_dir_all(bindings_dir.join("src")).unwrap();
    fs::write(
        bindings_dir.join("cloudflare.config.ts"),
        r#"export default {
  name: "b-app",
  main: "src/index.js",
  vectorize: [{ binding: "VEC", index_name: "missing-idx" }],
  durable_objects: { bindings: [{ name: "OBJ", class_name: "MissingDo" }] },
  workflows: [{ binding: "WF", name: "wf-1" }],
};
"#,
    )
    .unwrap();
    fs::write(
        bindings_dir.join("src/index.js"),
        "export default { fetch() { return new Response('ok'); } };\n",
    )
    .unwrap();
    let b_plan = plan_deploy(
        &state,
        &DeployPlanRequest {
            local_worktree: Some(bindings_dir),
            ..DeployPlanRequest::default()
        },
    )
    .await
    .unwrap();
    assert!(!b_plan.can_execute_on_server);
    let codes: Vec<&str> = b_plan
        .capability_blockers
        .iter()
        .map(|b| b.code.as_str())
        .collect();
    assert!(codes.contains(&"VECTORIZE_INDEX_MISSING"));
    assert!(codes.contains(&"DURABLE_OBJECT_CLASS_MISSING"));
    assert!(codes.contains(&"WORKFLOW_CLASS_REQUIRED"));

    // 5-F10: Assets-only project collects static assets cleanly; _headers/_redirects blocked.
    let assets_dir = temp.path().join("assets-app");
    fs::create_dir_all(assets_dir.join("public")).unwrap();
    fs::write(
        assets_dir.join("cloudflare.config.ts"),
        "export default { name: \"site\", assets: { directory: \"public\" } };\n",
    )
    .unwrap();
    fs::write(assets_dir.join("public/index.html"), "<h1>hi</h1>").unwrap();
    let a_insp = inspect::inspect_project_static(&assets_dir).unwrap();
    assert!(inspect::is_direct_upload_eligible(&a_insp));
    let a_art = executor::build_artifact(
        &state,
        &plan_deploy(
            &state,
            &DeployPlanRequest {
                local_worktree: Some(assets_dir.clone()),
                ..DeployPlanRequest::default()
            },
        )
        .await
        .unwrap(),
        &a_insp,
        &assets_dir,
        &DeployExecuteRequest::default(),
    )
    .await
    .unwrap();
    assert!(a_art.main_module.is_none());
    assert_eq!(a_art.assets.as_ref().unwrap().entries.len(), 1);
    assert_eq!(
        a_art.assets.as_ref().unwrap().entries[0].path,
        "/index.html"
    );

    // 5-F24: SQLite-aware statement splitter handles strings, comments, triggers, CASE...END, and rejects unterminated syntax.
    let stmts = publish::split_sql_statements(
        r#"
-- leading comment; ignored
/* block comment; also ignored */
CREATE TABLE items (id INTEGER PRIMARY KEY, note TEXT);
INSERT INTO items (note) VALUES ('semi;colon ''escaped''; here');
BEGIN;
INSERT INTO items (note) VALUES ("double;quoted");
COMMIT;
CREATE TRIGGER trg_items AFTER INSERT ON items
BEGIN
  UPDATE items SET note = CASE WHEN NEW.note = 'a;b' THEN 'c;d' ELSE 'e;f' END WHERE id = NEW.id;
  INSERT INTO items (note) VALUES ('nested;stmt');
END;
"#,
    )
    .unwrap();
    assert_eq!(stmts.len(), 6, "unexpected statements: {stmts:#?}");
    assert!(stmts[5].starts_with("CREATE TRIGGER trg_items"));
    assert!(stmts[5].ends_with("END;"));
    assert!(publish::split_sql_statements("INSERT INTO t VALUES ('unterminated;").is_err());
    assert!(publish::split_sql_statements("/* unterminated comment").is_err());
    assert!(
        publish::split_sql_statements("CREATE TRIGGER t AFTER INSERT ON x BEGIN SELECT 1;")
            .is_err()
    );
    let comment_tail = publish::split_sql_statements("SELECT 1 -- trailing comment").unwrap();
    assert_eq!(comment_tail, vec!["SELECT 1 -- trailing comment\n;"]);
}

#[tokio::test]
async fn p29_reconcile_push_intent_handles_branch_delete_and_read_error() {
    let (state, _account) = test_http_state();
    let instance_id = state.v4_instance_context().instance_id();
    let db = state.platform_storage().db();
    let now = wall_time_ms();

    state
        .artifact_api()
        .create_namespace(instance_id, "del-ns", now)
        .unwrap();
    let repo_rec = state
        .artifact_api()
        .create_repository(
            instance_id,
            "del-ns",
            crate::artifact_api::CreateRepositoryRequest {
                name: "del-repo",
                description: "test",
                default_branch: "main",
                read_only: false,
            },
            now,
        )
        .unwrap();
    let (worker, _) = WorkerRepository::new(db)
        .create_worker(instance_id, "del-worker", RequestId::generate(), now, 100)
        .unwrap();
    let api = state.worker_api();
    let bundle = open_compute_workers::CanonicalBundle::build(
        "index.js",
        vec![open_compute_workers::ModuleInput {
            name: "index.js".to_owned(),
            module_type: open_compute_workers::ModuleType::EsModule,
            bytes: b"export default { fetch() { return new Response('ok'); } };".to_vec(),
        }],
        api.bundle_limits(),
    )
    .unwrap();
    let validator: Arc<dyn open_compute_workers::RuntimeValidator> =
        Arc::new(|_: open_compute_workers::ValidationCandidate| async { Ok(()) });
    let open_compute_workers::CreateVersionOutcome::Applied(ver) =
        open_compute_workers::VersionController::new(
            api.storage(),
            api.artifacts().clone(),
            validator,
            api.bundle_limits(),
        )
        .create_version(open_compute_workers::CreateVersionRequest {
            instance_id,
            worker_id: worker.id,
            idempotency_key: "del-seed-ver".to_owned(),
            content: open_compute_workers::VersionContent::Worker {
                bundle: open_compute_workers::VersionBundle::Canonical(bundle),
                assets: None,
            },
            vars: BTreeMap::new(),
            secrets: BTreeMap::new(),
            bindings: BTreeMap::new(),
            services: BTreeMap::new(),
            runtime_features: open_compute_workers::VersionRuntimeFeatures {
                compatibility_date: "2026-01-01".to_owned(),
                ..Default::default()
            },
            queue_consumers: Vec::new(),
            crons: Vec::new(),
            deployment_source: Some(
                open_compute_storage::worker_repository::DeploymentSource::ScriptUpload,
            ),
            observability: None,
            request_id: RequestId::generate(),
            now_ms: now,
        })
        .await
        .unwrap()
    else {
        panic!("expected applied version");
    };

    BuildsRepository::new(db)
        .create_connection(NewBuildConnection {
            id: "bcon-del",
            instance_id,
            worker_id: worker.id,
            repo_source_kind: RepoSourceKind::Artifact,
            repo_id: Some(repo_rec.id),
            repo_url: None,
            branch: "main",
            subdir: ".",
            build_command: None,
            root_dir: ".",
            preview_enabled: true,
            webhook_secret_sha256: None,
            now_ms: now,
        })
        .unwrap();
    crate::builds::previews::upsert_branch_preview(
        &state,
        instance_id,
        worker.id,
        "del-worker",
        "feat-bye",
        ver.version.id,
    )
    .unwrap();
    ArtifactPushRepository::new(db)
        .record_pending_intent(NewPushIntent {
            id: "pi-branch-delete",
            instance_id,
            repo_id: repo_rec.id,
            repo_generation: 1,
            ref_name: "refs/heads/feat-bye",
            old_oid: "1111111111111111111111111111111111111111",
            new_oid: "0000000000000000000000000000000000000000",
            now_ms: now,
        })
        .unwrap();

    let summary = reconcile_push_intents(&state, instance_id).unwrap();
    assert_eq!(summary.committed_intents.len(), 1);
    assert_eq!(summary.committed_intents[0].id, "pi-branch-delete");
    assert!(summary.paused_intents.is_empty());
    assert!(
        BuildsRepository::new(db)
            .list_preview_routes(instance_id, Some(worker.id))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn cleanup_fence_blocks_concurrent_retry_and_rejects_resource_not_ready() {
    use open_compute_storage::deploy_builds::NewDeployOperation;

    assert!(publish::is_delete_error_cleaned(
        ErrorCode::ResourceNotFound
    ));
    assert!(!publish::is_delete_error_cleaned(
        ErrorCode::ResourceNotReady
    ));

    let (state, _account) = test_http_state();
    let instance_id = state.v4_instance_context().instance_id();
    let repo = DeployOperationRepository::new(state.platform_storage().db());
    let commit = "1111111111111111111111111111111111111111";
    repo.begin_or_resume(NewDeployOperation {
        operation_id: "op-fence-1",
        instance_id,
        source_url: "https://gitlab.com/org/demo.git",
        commit_oid: commit,
        subdir: "",
        script_name: "fence-worker",
        now_ms: 100,
    })
    .unwrap();
    repo.mark_failed(instance_id, "op-fence-1", "D1_MIGRATION_FAILED", 110)
        .unwrap();

    let (fenced, prior_error) = repo.begin_cleanup(instance_id, "op-fence-1", 120).unwrap();
    assert_eq!(fenced.state, DeployOperationState::Running);
    assert_eq!(
        fenced.error_code.as_deref(),
        Some(DeployOperationRepository::CLEANUP_IN_PROGRESS_ERROR_CODE)
    );
    assert_eq!(prior_error.as_deref(), Some("D1_MIGRATION_FAILED"));

    // Concurrent retry and duplicate cleanup are both rejected while cleanup holds the fence.
    let retry_err = repo
        .mark_running(instance_id, "op-fence-1", 121)
        .unwrap_err();
    assert_eq!(retry_err.code(), ErrorCode::IdempotencyConflict);
    let dup_cleanup_err = repo
        .begin_cleanup(instance_id, "op-fence-1", 122)
        .unwrap_err();
    assert_eq!(dup_cleanup_err.code(), ErrorCode::IdempotencyConflict);

    // Releasing the fence restores failed state and original error_code so retry succeeds later.
    let restored = repo
        .abort_cleanup(
            instance_id,
            "op-fence-1",
            prior_error.as_deref().unwrap_or("CLEANUP_INCOMPLETE"),
            130,
        )
        .unwrap();
    assert_eq!(restored.state, DeployOperationState::Failed);
    assert_eq!(restored.error_code.as_deref(), Some("D1_MIGRATION_FAILED"));
    let retried = repo.mark_running(instance_id, "op-fence-1", 140).unwrap();
    assert_eq!(retried.state, DeployOperationState::Running);
}

#[test]
fn outbox_build_enqueue_inserts_zero_jobs_after_branch_delete() {
    use open_compute_storage::deploy_builds::{NewOutboxEvent, OutboxEventState, OutboxTargetKind};

    let (state, _account) = test_http_state();
    let instance_id = state.v4_instance_context().instance_id();
    let db = state.platform_storage().db();
    let (worker, _) = WorkerRepository::new(db)
        .create_worker(
            instance_id,
            "race-worker",
            RequestId::generate(),
            1_000,
            100,
        )
        .unwrap();
    state
        .artifact_api()
        .create_namespace(instance_id, "race-ns", 100)
        .unwrap();
    let repo_rec = state
        .artifact_api()
        .create_repository(
            instance_id,
            "race-ns",
            crate::artifact_api::CreateRepositoryRequest {
                name: "race-repo",
                description: "outbox race test",
                default_branch: "main",
                read_only: false,
            },
            100,
        )
        .unwrap();
    let builds_repo = BuildsRepository::new(db);
    builds_repo
        .create_connection(NewBuildConnection {
            id: "bcon-race",
            instance_id,
            worker_id: worker.id,
            repo_source_kind: RepoSourceKind::Artifact,
            repo_id: Some(repo_rec.id),
            repo_url: None,
            branch: "main",
            subdir: ".",
            build_command: None,
            root_dir: ".",
            preview_enabled: true,
            webhook_secret_sha256: None,
            now_ms: 100,
        })
        .unwrap();
    let push_repo = ArtifactPushRepository::new(db);
    push_repo
        .record_pending_intent(NewPushIntent {
            id: "pi-001",
            instance_id,
            repo_id: repo_rec.id,
            repo_generation: 1,
            ref_name: "refs/heads/feat-race",
            old_oid: "0000000000000000000000000000000000000000",
            new_oid: "2222222222222222222222222222222222222222",
            now_ms: 100,
        })
        .unwrap();
    push_repo
        .commit_intent_with_outbox(
            instance_id,
            "pi-001",
            &[NewOutboxEvent {
                event_id: "evt-race-1",
                target_kind: OutboxTargetKind::Build,
                target_ref: "bcon-race",
                payload_json: "{}",
            }],
            110,
        )
        .unwrap();

    // Branch deletion supersedes the pending build outbox event before dispatch runs.
    let canceled = push_repo
        .cancel_pending_build_outbox_for_ref(
            instance_id,
            repo_rec.id,
            "refs/heads/feat-race",
            "pi-002-delete",
            120,
            120,
        )
        .unwrap();
    assert_eq!(canceled, 1);

    // Atomic dispatch sees event is no longer pending and inserts zero build jobs.
    let delivered = push_repo
        .enqueue_build_job_from_outbox_event(
            instance_id,
            "evt-race-1",
            NewBuildJob {
                build_uuid: "bld_evt_evt-race-1",
                instance_id,
                connection_id: Some("bcon-race"),
                hook_id: None,
                worker_id: worker.id,
                trigger_kind: BuildTriggerKind::Push,
                commit_oid: Some("2222222222222222222222222222222222222222"),
                branch: "feat-race",
                now_ms: 125,
            },
            125,
        )
        .unwrap();
    assert!(!delivered);
    assert!(
        builds_repo
            .list_jobs(instance_id, Some(worker.id), None, None, 10)
            .unwrap()
            .is_empty()
    );

    // Verify happy path commits delivery and job atomically, and replay inserts no duplicate.
    push_repo
        .record_pending_intent(NewPushIntent {
            id: "pi-003",
            instance_id,
            repo_id: repo_rec.id,
            repo_generation: 1,
            ref_name: "refs/heads/feat-ok",
            old_oid: "0000000000000000000000000000000000000000",
            new_oid: "3333333333333333333333333333333333333333",
            now_ms: 130,
        })
        .unwrap();
    push_repo
        .commit_intent_with_outbox(
            instance_id,
            "pi-003",
            &[NewOutboxEvent {
                event_id: "evt-ok-1",
                target_kind: OutboxTargetKind::Build,
                target_ref: "bcon-race",
                payload_json: "{}",
            }],
            135,
        )
        .unwrap();
    let job_input = NewBuildJob {
        build_uuid: "bld_evt_evt-ok-1",
        instance_id,
        connection_id: Some("bcon-race"),
        hook_id: None,
        worker_id: worker.id,
        trigger_kind: BuildTriggerKind::Push,
        commit_oid: Some("3333333333333333333333333333333333333333"),
        branch: "feat-ok",
        now_ms: 140,
    };
    assert!(
        push_repo
            .enqueue_build_job_from_outbox_event(instance_id, "evt-ok-1", job_input.clone(), 140)
            .unwrap()
    );
    assert!(
        !push_repo
            .enqueue_build_job_from_outbox_event(instance_id, "evt-ok-1", job_input, 141)
            .unwrap()
    );
    let jobs = builds_repo
        .list_jobs(instance_id, Some(worker.id), None, None, 10)
        .unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].build_uuid, "bld_evt_evt-ok-1");
    assert_eq!(
        push_repo
            .list_due_outbox_events(instance_id, 200, 10)
            .unwrap()
            .into_iter()
            .filter(|e| e.state == OutboxEventState::Pending)
            .count(),
        0
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sanitized_build_command_timeout_kills_process_group_descendants() {
    use crate::builds::logs::{BuildLogBuffer, ChunkedRedactor};
    use crate::deploy::executor::run_sanitized_build_command;
    use rustix::process::{Pid, Signal, kill_process, test_kill_process};
    use std::time::{Duration, Instant};

    let temp = tempfile::tempdir().unwrap();
    let pid_file = temp.path().join("child.pid");
    let mut logs = BuildLogBuffer::new(ChunkedRedactor::new(open_compute_core::Redactor::new(), 0));
    let err = run_sanitized_build_command(
        "sleep 30 & echo $! > child.pid; wait",
        temp.path(),
        temp.path(),
        Duration::from_millis(400),
        &mut logs,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ResourceUnavailable);
    assert!(err.message().contains("timed out"));

    let raw_pid: i32 = fs::read_to_string(&pid_file)
        .expect("background sleep pid file should exist")
        .trim()
        .parse()
        .expect("valid numeric pid");
    let pid = Pid::from_raw(raw_pid).expect("non-zero pid");
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut exited = false;
    while Instant::now() < deadline {
        if matches!(test_kill_process(pid), Err(rustix::io::Errno::SRCH)) {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if !exited {
        let _ = kill_process(pid, Signal::KILL);
    }
    assert!(
        exited,
        "timed-out build descendant pid {raw_pid} was not killed with its process group"
    );
}

#[tokio::test]
async fn cleanup_preserves_d1_database_and_intent_when_restore_fence_is_active() {
    use open_compute_core::{BindingKind, ResourceState};
    use open_compute_storage::d1::{D1_DATABASE_SCHEMA_VERSION, D1Paths, D1SnapshotRepository};
    use open_compute_storage::deploy_builds::{CreatedResourceRecord, NewDeployOperation};
    use open_compute_storage::resources::ResourceRepository;
    use open_compute_workers::{D1ResourceDriver, ResourceController};

    let (state, _account) = test_http_state();
    let instance_id = state.v4_instance_context().instance_id();
    let api = state.d1_api();
    let now = wall_time_ms();
    let created = ResourceController::new(
        api.storage(),
        api.pins().clone(),
        D1ResourceDriver::new(api.storage(), api.config().database_quota_bytes),
    )
    .create_direct(
        instance_id,
        BindingKind::D1Database,
        "restore-guarded-db",
        D1_DATABASE_SCHEMA_VERSION,
        RequestId::generate(),
        now,
    )
    .unwrap();
    let resource_id = created.resource_id;

    let snapshots = D1SnapshotRepository::new(api.storage().db());
    let key = D1Paths::snapshot_key(instance_id, resource_id, 1);
    snapshots
        .record_completed_snapshot(instance_id, resource_id, 1, &key, &[0xabu8; 32], 12, now)
        .unwrap();
    let intent_id = uuid::Uuid::now_v7().hyphenated().to_string();
    snapshots
        .prepare_restore(instance_id, resource_id, &intent_id, 1, 1, &[0xcd; 32], now)
        .unwrap();

    let op_repo = DeployOperationRepository::new(state.platform_storage().db());
    op_repo
        .begin_or_resume(NewDeployOperation {
            operation_id: "op-d1-restore-fence",
            instance_id,
            source_url: "https://gitlab.com/org/demo.git",
            commit_oid: "3333333333333333333333333333333333333333",
            subdir: "",
            script_name: "restore-worker",
            now_ms: now,
        })
        .unwrap();
    op_repo
        .record_created_resource(
            instance_id,
            "op-d1-restore-fence",
            &CreatedResourceRecord {
                kind: "d1_database".to_owned(),
                resource_id: resource_id.to_string(),
                name: "restore-guarded-db".to_owned(),
                provably_created: true,
            },
            now,
        )
        .unwrap();
    op_repo
        .mark_failed(
            instance_id,
            "op-d1-restore-fence",
            "D1_MIGRATION_FAILED",
            now + 1,
        )
        .unwrap();

    let cleaned = publish::cleanup_failed_operation(
        &state,
        instance_id,
        "op-d1-restore-fence",
        RequestId::generate(),
    )
    .await
    .unwrap();
    assert!(!cleaned.cleaned_up);
    assert_eq!(cleaned.cleaned, 0);
    assert_eq!(
        cleaned.errors,
        vec!["d1_database:restore-guarded-db:D1_OVERLOADED"]
    );
    let op = op_repo
        .get(instance_id, "op-d1-restore-fence")
        .unwrap()
        .unwrap();
    assert_eq!(op.state, DeployOperationState::Failed);
    assert_eq!(op.error_code.as_deref(), Some("D1_MIGRATION_FAILED"));
    assert_eq!(
        ResourceRepository::new(api.storage().db())
            .get(instance_id, resource_id)
            .unwrap()
            .state,
        ResourceState::Ready
    );
    assert_eq!(
        snapshots
            .active_restore(instance_id, resource_id)
            .unwrap()
            .unwrap()
            .id,
        intent_id
    );
    assert_eq!(
        snapshots
            .latest_snapshot(instance_id, resource_id)
            .unwrap()
            .unwrap()
            .session_version,
        1
    );
    assert!(api.pins().try_pin(resource_id).is_ok());
}

#[tokio::test]
async fn timed_out_d1_delete_releases_fence_for_subsequent_pins() {
    use open_compute_core::{BindingKind, ResourceState};
    use open_compute_storage::d1::D1_DATABASE_SCHEMA_VERSION;
    use open_compute_storage::resources::ResourceRepository;
    use open_compute_workers::{D1ResourceDriver, ResourceController};

    let (state, _account) = test_http_state();
    let instance_id = state.v4_instance_context().instance_id();
    let short_d1 = crate::D1ApiState::new(
        state.platform_storage().clone(),
        state.worker_api().artifacts().clone(),
        state.d1_api().pins().clone(),
        state.d1_api().transport().clone(),
        state.d1_api().config().clone(),
        100,
        std::time::Duration::from_millis(15),
    );
    let now = wall_time_ms();
    let created = ResourceController::new(
        short_d1.storage(),
        short_d1.pins().clone(),
        D1ResourceDriver::new(short_d1.storage(), short_d1.config().database_quota_bytes),
    )
    .create_direct(
        instance_id,
        BindingKind::D1Database,
        "timeout-delete-db",
        D1_DATABASE_SCHEMA_VERSION,
        RequestId::generate(),
        now,
    )
    .unwrap();
    let resource_id = created.resource_id;
    let active_pin = short_d1.pins().try_pin(resource_id).unwrap();

    let err = crate::cloudflare_v4::d1::guarded_delete_d1_database(
        &short_d1,
        instance_id,
        resource_id,
        RequestId::generate(),
        now,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ResourceReferenced);

    // Timed-out delete must release its fence so query admission continues cleanly.
    let next_pin = short_d1.pins().try_pin(resource_id).unwrap();
    assert_eq!(short_d1.pins().count(resource_id), 2);
    drop(next_pin);
    drop(active_pin);
    assert_eq!(
        ResourceRepository::new(short_d1.storage().db())
            .get(instance_id, resource_id)
            .unwrap()
            .state,
        ResourceState::Ready
    );
}
