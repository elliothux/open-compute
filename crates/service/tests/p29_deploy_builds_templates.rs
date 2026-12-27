//! Real-`ocd` end-to-end integration test for P29 unified deploy pipeline and verified starter templates
//! (`kv-counter`, `d1-tasks` with SQL migrations, `r2-files`), idempotent retry, resource reuse, and provenance.

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HOST};
use serde_json::Value;
use std::fs;
use std::io::{BufRead as _, BufReader};
use std::process::{Command, Stdio};
use std::time::Duration;

#[tokio::test]
async fn real_ocd_deploys_all_three_verified_templates_and_serves_live_traffic() {
    let temp = tempfile::Builder::new()
        .prefix("oc-p29-live-")
        .tempdir_in("/tmp")
        .expect("create /tmp tempdir for portable ocd");
    let data_dir = temp.path().join("data");

    let mut child = Command::new(env!("CARGO_BIN_EXE_ocd"))
        .args([
            "portable",
            "--data-dir",
            data_dir.to_str().expect("utf8 data dir"),
            "--listen",
            "127.0.0.1:0",
            "--lifetime-stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn real ocd portable");

    let _stdin_guard = child.stdin.take().expect("portable stdin");
    let stdout = child.stdout.take().expect("portable stdout");
    let mut reader = BufReader::new(stdout);
    let mut ready_line = String::new();
    reader
        .read_line(&mut ready_line)
        .expect("read portable ready JSON line");
    let ready: Value = serde_json::from_str(&ready_line).expect("parse portable ready JSON");
    assert_eq!(ready["event"], "ready", "unexpected output: {ready_line}");

    let account = ready["instanceId"].as_str().expect("instanceId").to_owned();
    let api_base = ready["apiBaseUrl"].as_str().expect("apiBaseUrl").to_owned();
    let origin = ready["origin"].as_str().expect("origin").to_owned();
    let port = url::Url::parse(&origin)
        .expect("parse origin")
        .port()
        .expect("origin port");
    let admin_token = fs::read_to_string(data_dir.join("run/keys/admin.token"))
        .expect("read portable admin token")
        .trim()
        .to_owned();

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("build reqwest client");

    // 1. Verify signed template catalog over live HTTP API.
    let tpl_resp = client
        .get(format!(
            "{api_base}/accounts/{account}/open-compute/templates"
        ))
        .header(AUTHORIZATION, format!("Bearer {admin_token}"))
        .send()
        .await
        .expect("GET templates");
    assert_eq!(tpl_resp.status(), 200);
    let tpl_json: Value = serde_json::from_slice(&tpl_resp.bytes().await.unwrap()).unwrap();
    assert_eq!(tpl_json["success"], true);
    assert_eq!(tpl_json["result"]["signature_verified"], true);
    assert_eq!(tpl_json["result"]["templates"].as_array().unwrap().len(), 3);

    // 2. Plan & Deploy `kv-counter`, test idempotent retry, resource reuse, live KV read/write, and provenance.
    let kv_plan = post_json(
        &client,
        &format!("{api_base}/accounts/{account}/open-compute/deploy/plan"),
        &admin_token,
        serde_json::json!({ "template_id": "kv-counter" }),
    )
    .await;
    assert_eq!(kv_plan["success"], true);
    assert_eq!(kv_plan["result"]["build_mode"], "direct_upload");
    assert_eq!(kv_plan["result"]["bindings"][0]["action"], "create");

    let kv_exec = post_json(
        &client,
        &format!("{api_base}/accounts/{account}/open-compute/deploy/execute"),
        &admin_token,
        serde_json::json!({
            "template_id": "kv-counter",
            "operation_id": "op-kv-idempotent-1"
        }),
    )
    .await;
    assert_eq!(kv_exec["success"], true, "kv deploy failed: {kv_exec}");
    let kv_version_id = kv_exec["result"]["version_id"]
        .as_str()
        .expect("kv version_id")
        .to_owned();

    // Idempotent retry returns the exact same version_id!
    let kv_retry = post_json(
        &client,
        &format!("{api_base}/accounts/{account}/open-compute/deploy/execute"),
        &admin_token,
        serde_json::json!({
            "template_id": "kv-counter",
            "operation_id": "op-kv-idempotent-1"
        }),
    )
    .await;
    assert_eq!(kv_retry["result"]["version_id"], kv_version_id);

    // Re-plan shows existing KV namespace is now reused!
    let kv_replan = post_json(
        &client,
        &format!("{api_base}/accounts/{account}/open-compute/deploy/plan"),
        &admin_token,
        serde_json::json!({ "template_id": "kv-counter" }),
    )
    .await;
    assert_eq!(kv_replan["result"]["bindings"][0]["action"], "reuse");

    // Live traffic to `kv-counter` Worker: 0 -> 1 -> 2.
    let kv_host = format!("kv-counter.{account}.localhost:{port}");
    let c0: Value = serde_json::from_slice(
        &client
            .get(format!("{origin}/"))
            .header(HOST, &kv_host)
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(c0["count"], 0);
    let c1: Value = serde_json::from_slice(
        &client
            .post(format!("{origin}/increment"))
            .header(HOST, &kv_host)
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(c1["count"], 1);
    let c2: Value = serde_json::from_slice(
        &client
            .post(format!("{origin}/increment"))
            .header(HOST, &kv_host)
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(c2["count"], 2);

    // Check immutable version provenance!
    let prov_resp = client
        .get(format!(
            "{api_base}/accounts/{account}/builds/versions/{kv_version_id}/provenance"
        ))
        .header(AUTHORIZATION, format!("Bearer {admin_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(prov_resp.status(), 200);
    let prov: Value = serde_json::from_slice(&prov_resp.bytes().await.unwrap()).unwrap();
    assert_eq!(prov["result"]["template_id"], "kv-counter");
    assert_eq!(prov["result"]["source_kind"], "template");

    // 3. Deploy `d1-tasks` (with SQL migrations!) and verify live D1 POST + GET.
    let d1_exec = post_json(
        &client,
        &format!("{api_base}/accounts/{account}/open-compute/deploy/execute"),
        &admin_token,
        serde_json::json!({
            "template_id": "d1-tasks",
            "acknowledge_d1_migrations": true
        }),
    )
    .await;
    assert_eq!(d1_exec["success"], true, "d1 deploy failed: {d1_exec}");

    let d1_host = format!("d1-tasks.{account}.localhost:{port}");
    let created_task = client
        .post(format!("{origin}/tasks"))
        .header(HOST, &d1_host)
        .header(CONTENT_TYPE, "application/json")
        .body(r#"{"title":"Ship P29"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(created_task.status(), 201);
    let tasks_list: Value = serde_json::from_slice(
        &client
            .get(format!("{origin}/tasks"))
            .header(HOST, &d1_host)
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(tasks_list["tasks"][0]["title"], "Ship P29");

    // 4. Deploy `r2-files` and verify live R2 PUT + GET.
    let r2_exec = post_json(
        &client,
        &format!("{api_base}/accounts/{account}/open-compute/deploy/execute"),
        &admin_token,
        serde_json::json!({ "template_id": "r2-files" }),
    )
    .await;
    assert_eq!(r2_exec["success"], true, "r2 deploy failed: {r2_exec}");

    let r2_host = format!("r2-files.{account}.localhost:{port}");
    let put_resp = client
        .put(format!("{origin}/files/hello.txt"))
        .header(HOST, &r2_host)
        .body("hello from r2 template")
        .send()
        .await
        .unwrap();
    assert_eq!(put_resp.status(), 201);
    let get_resp = client
        .get(format!("{origin}/files/hello.txt"))
        .header(HOST, &r2_host)
        .send()
        .await
        .unwrap();
    assert_eq!(get_resp.status(), 200);
    assert_eq!(get_resp.text().await.unwrap(), "hello from r2 template");

    // 5. 5-F2: Re-deploying `d1-tasks` with a new operation_id skips already-applied migrations via `__open_compute_migrations`!
    let d1_redeploy = post_json(
        &client,
        &format!("{api_base}/accounts/{account}/open-compute/deploy/execute"),
        &admin_token,
        serde_json::json!({
            "template_id": "d1-tasks",
            "operation_id": "op-d1-redeploy-2",
            "acknowledge_d1_migrations": true
        }),
    )
    .await;
    assert_eq!(
        d1_redeploy["success"], true,
        "d1 redeploy failed: {d1_redeploy}"
    );

    // 6. 5-F17: Cleanup endpoint is reachable (404 for unknown op, 400 for succeeded op).
    let cleanup_missing = client
        .post(format!(
            "{api_base}/accounts/{account}/open-compute/deploy/operations/op-does-not-exist/cleanup"
        ))
        .header(AUTHORIZATION, format!("Bearer {admin_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(cleanup_missing.status(), 404);
    let cleanup_succeeded = client
        .post(format!(
            "{api_base}/accounts/{account}/open-compute/deploy/operations/op-kv-idempotent-1/cleanup"
        ))
        .header(AUTHORIZATION, format!("Bearer {admin_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(cleanup_succeeded.status(), 400);

    // 7. 5-F6: CLI local_build runs in sanitized env (zero token leak) and publishes through v4 API!
    let local_app = temp.path().join("cli-local-app");
    fs::create_dir_all(&local_app).unwrap();
    fs::write(
        local_app.join("cloudflare.config.ts"),
        r#"export default {
  name: "cli-built-app",
  main: "dist/index.js",
  compatibility_date: "2026-01-01",
  build: {
    command: "mkdir -p dist && printf 'export default { fetch() { return new Response(\"token-len=%s\"); } };\n' \"${#OPEN_COMPUTE_API_TOKEN}\" > dist/index.js"
  }
};
"#,
    )
    .unwrap();
    // Local build commands must fail closed without explicit `--build-mode local_build`.
    for extra_args in [vec![], vec!["--build-mode", "direct_upload"]] {
        let mut args = vec![
            "deploy",
            local_app.to_str().unwrap(),
            "--api-url",
            &origin,
            "--account-id",
            &account,
            "--yes",
            "--json",
        ];
        args.extend(extra_args.iter().copied());
        let rejected = Command::new(env!("CARGO_BIN_EXE_ocd"))
            .args(&args)
            .env("OPEN_COMPUTE_API_TOKEN", &admin_token)
            .output()
            .expect("run ocd deploy without explicit local_build");
        assert!(
            !rejected.status.success(),
            "expected rejection without --build-mode local_build for {extra_args:?}"
        );
        let stderr = String::from_utf8_lossy(&rejected.stderr);
        assert!(
            stderr.contains("--build-mode local_build"),
            "expected actionable error mentioning --build-mode local_build, got: {stderr}"
        );
    }

    let cli_out = Command::new(env!("CARGO_BIN_EXE_ocd"))
        .args([
            "deploy",
            local_app.to_str().unwrap(),
            "--api-url",
            &origin,
            "--account-id",
            &account,
            "--build-mode",
            "local_build",
            "--yes",
            "--json",
        ])
        .env("OPEN_COMPUTE_API_TOKEN", &admin_token)
        .output()
        .expect("run ocd deploy local_build");
    assert!(
        cli_out.status.success(),
        "cli local_build failed: stdout={} stderr={}",
        String::from_utf8_lossy(&cli_out.stdout),
        String::from_utf8_lossy(&cli_out.stderr)
    );
    let cli_host = format!("cli-built-app.{account}.localhost:{port}");
    let cli_live = client
        .get(format!("{origin}/"))
        .header(HOST, &cli_host)
        .send()
        .await
        .unwrap();
    assert_eq!(cli_live.status(), 200);
    assert_eq!(cli_live.text().await.unwrap(), "token-len=0");

    // 8. 5-F1: Real-daemon background build scheduler executes a triggered build job automatically
    // without calling scheduler functions directly!
    let ns_resp = post_json(
        &client,
        &format!("{api_base}/accounts/{account}/artifacts/namespaces"),
        &admin_token,
        serde_json::json!({ "namespace": "p29-auto" }),
    )
    .await;
    assert_eq!(ns_resp["success"], true, "create namespace: {ns_resp}");
    let repo_resp = post_json(
        &client,
        &format!("{api_base}/accounts/{account}/artifacts/namespaces/p29-auto/repos"),
        &admin_token,
        serde_json::json!({ "name": "auto-worker", "description": "scheduler e2e" }),
    )
    .await;
    assert_eq!(repo_resp["success"], true, "create repo: {repo_resp}");
    let repo_id = repo_resp["result"]["id"]
        .as_str()
        .expect("repo id")
        .to_owned();
    let repo_token = repo_resp["result"]["token"]
        .as_str()
        .expect("repo token")
        .to_owned();

    // Seed a real ESM Worker commit directly via Git Smart HTTP push!
    let seed_dir = temp.path().join("auto-worker-src");
    fs::create_dir_all(seed_dir.join("src")).unwrap();
    fs::write(
        seed_dir.join("cloudflare.config.ts"),
        "export default { name: \"auto-built-worker\", main: \"src/index.js\", compatibility_date: \"2026-01-01\" };\n",
    )
    .unwrap();
    fs::write(
        seed_dir.join("src/index.js"),
        "export default { fetch() { return new Response('auto-scheduler-ok'); } };\n",
    )
    .unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@open-compute.dev"][..],
        &["config", "user.name", "Test"][..],
        &["add", "."][..],
        &["commit", "-m", "initial"][..],
    ] {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(&seed_dir)
                .status()
                .unwrap()
                .success()
        );
    }
    let git_url = format!("{origin}/git/{account}/p29-auto/auto-worker.git");
    let push_auth = format!(
        "Authorization: Basic {}",
        base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            format!("git:{repo_token}")
        )
    );
    let push_status = Command::new("git")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "http.extraHeader")
        .env("GIT_CONFIG_VALUE_0", &push_auth)
        .args(["push", &git_url, "HEAD:refs/heads/main"])
        .current_dir(&seed_dir)
        .status()
        .expect("git push to artifacts repo");
    assert!(push_status.success(), "git push to {git_url} failed");

    // Seed `auto-built-worker` through deploy/execute so we obtain its exact WorkerId UUIDv7.
    let seed_exec = post_json(
        &client,
        &format!("{api_base}/accounts/{account}/open-compute/deploy/execute"),
        &admin_token,
        serde_json::json!({
            "template_id": "kv-counter",
            "script_name": "auto-built-worker"
        }),
    )
    .await;
    assert_eq!(seed_exec["success"], true, "seed auto worker: {seed_exec}");
    let auto_worker_id = seed_exec["result"]["worker_id"]
        .as_str()
        .expect("seeded worker_id")
        .to_owned();

    let conn_resp = post_json(
        &client,
        &format!("{api_base}/accounts/{account}/builds/connections"),
        &admin_token,
        serde_json::json!({
            "worker_id": auto_worker_id,
            "repo_source_kind": "artifact",
            "repo_id": repo_id,
            "branch": "main",
            "subdir": ".",
            "preview_enabled": true
        }),
    )
    .await;
    assert_eq!(
        conn_resp["success"], true,
        "create build connection: {conn_resp}"
    );
    let conn_id = conn_resp["result"]["id"].as_str().expect("conn id");

    let job_resp = post_json(
        &client,
        &format!("{api_base}/accounts/{account}/builds/jobs"),
        &admin_token,
        serde_json::json!({
            "worker_id": auto_worker_id,
            "connection_id": conn_id,
            "branch": "main"
        }),
    )
    .await;
    assert_eq!(job_resp["success"], true, "trigger build job: {job_resp}");
    let build_uuid = job_resp["result"]["build_uuid"]
        .as_str()
        .expect("build_uuid")
        .to_owned();

    // Poll until the background scheduler completes the job automatically!
    let mut final_status = String::new();
    for _ in 0..80 {
        let poll = client
            .get(format!(
                "{api_base}/accounts/{account}/builds/jobs/{build_uuid}"
            ))
            .header(AUTHORIZATION, format!("Bearer {admin_token}"))
            .send()
            .await
            .unwrap();
        let poll_json: Value = serde_json::from_slice(&poll.bytes().await.unwrap()).unwrap();
        final_status = poll_json["result"]["status"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        if matches!(final_status.as_str(), "succeeded" | "failed" | "canceled") {
            assert_eq!(final_status, "succeeded", "build job failed: {poll_json}");
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(
        final_status, "succeeded",
        "background scheduler did not complete build job"
    );

    let auto_host = format!("auto-built-worker.{account}.localhost:{port}");
    let auto_live = client
        .get(format!("{origin}/"))
        .header(HOST, &auto_host)
        .send()
        .await
        .unwrap();
    assert_eq!(auto_live.status(), 200);
    assert_eq!(auto_live.text().await.unwrap(), "auto-scheduler-ok");

    // Shut down portable ocd cleanly by closing stdin.
    drop(_stdin_guard);
    let _ = child.wait();
}

async fn post_json(client: &reqwest::Client, url: &str, bearer: &str, payload: Value) -> Value {
    let resp = client
        .post(url)
        .header(AUTHORIZATION, format!("Bearer {bearer}"))
        .header(CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&payload).unwrap())
        .send()
        .await
        .expect("POST request");
    serde_json::from_slice(&resp.bytes().await.unwrap()).expect("parse JSON response")
}
