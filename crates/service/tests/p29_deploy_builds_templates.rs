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
