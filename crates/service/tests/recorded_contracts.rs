//! Portable Cloudflare recordings and live `ocd portable` contract checks
//! against an isolated, offline local daemon.

#[allow(dead_code, reason = "this Gate uses only process startup and shutdown")]
#[path = "workflow_support/platform_process.rs"]
mod platform_process;

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HOST};
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, Instant};

const MIN_RECORDED_FIXTURES: usize = 9;
const COMPAT_DATE: &str = "2026-09-08";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portable_recordings_match_local_ocd() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("ocd.log");
    let mut process = platform_process::spawn_portable(&log);
    let deployer_token = process.deployer_token().to_owned();
    let mut command = tokio::process::Command::new("bun");
    command.env_clear();
    for key in ["PATH", "TMPDIR", "TMP", "TEMP"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    #[cfg(windows)]
    for key in [
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "PATHEXT",
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let output = tokio::time::timeout(
        Duration::from_secs(1200),
        command
            .current_dir(&root)
            .args(["test/conformance/differential.ts", "--local"])
            .env("HOME", temp.path().join("home"))
            .env("OPEN_COMPUTE_ENDPOINT", process.origin())
            .env("OPEN_COMPUTE_PUBLIC_ENDPOINT", process.origin())
            .env("OPEN_COMPUTE_ACCOUNT_ID", process.account_id())
            .env("OPEN_COMPUTE_ADMIN_TOKEN", &deployer_token)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    process.stop().await;
    assert!(
        !output
            .stdout
            .windows(deployer_token.len())
            .any(|value| value == deployer_token.as_bytes()),
        "deployer token leaked into differential stdout"
    );
    assert!(
        output.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = std::str::from_utf8(&output.stdout).expect("differential stdout must be UTF-8");
    let report_line = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .expect("differential stdout must emit a final JSON report line");
    let report: Value = serde_json::from_str(report_line).unwrap_or_else(|err| {
        panic!("differential report line must be valid JSON ({err}): {report_line}")
    });
    assert_eq!(report["status"], "passed", "report={report}");
    let cases = report["cases"]
        .as_array()
        .expect("differential report must include cases array");
    assert!(
        cases.len() >= MIN_RECORDED_FIXTURES,
        "expected at least {MIN_RECORDED_FIXTURES} recorded contract fixtures, executed {}: {report}",
        cases.len()
    );
    assert!(
        cases.iter().all(|case| case["status"] == "passed"),
        "all recorded contract fixtures must pass: {report}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portable_contracts_cover_queues_dlq_do_alarm_rollback_and_errors() {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("ocd-portable-contracts.log");
    let mut process = platform_process::spawn_portable(&log);
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    let ctx = PortableClient {
        http: client,
        origin: process.origin().to_owned(),
        account: process.account_id().to_owned(),
        token: process.deployer_token().to_owned(),
    };

    verify_cf_error_envelopes(&ctx).await;
    verify_worker_version_rollback(&ctx).await;
    verify_do_alarm(&ctx).await;
    verify_queue_consumer_and_dlq(&ctx).await;

    process.stop().await;
}

struct PortableClient {
    http: reqwest::Client,
    origin: String,
    account: String,
    token: String,
}

impl PortableClient {
    fn v4_url(&self, path: &str) -> String {
        format!("{}/client/v4/accounts/{}{path}", self.origin, self.account)
    }

    async fn v4_json(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut req = self
            .http
            .request(method, self.v4_url(path))
            .header(AUTHORIZATION, format!("Bearer {}", self.token));
        if let Some(payload) = body {
            req = req
                .header(CONTENT_TYPE, "application/json")
                .body(payload.to_string());
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await.unwrap();
        let parsed: Value = serde_json::from_slice(&bytes).unwrap_or_else(|err| {
            panic!(
                "expected JSON response from {path} (status={status}): {err}: {}",
                String::from_utf8_lossy(&bytes)
            )
        });
        (status, parsed)
    }

    async fn upload_worker_multipart(
        &self,
        method: reqwest::Method,
        path: &str,
        metadata: &Value,
        script_js: &str,
    ) -> (u16, Value) {
        let boundary = "ocd-portable-contract-boundary";
        let payload = format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"metadata\"\r\n\
             Content-Type: application/json\r\n\r\n\
             {metadata}\r\n\
             --{boundary}\r\n\
             Content-Disposition: form-data; name=\"index.js\"; filename=\"index.js\"\r\n\
             Content-Type: application/javascript+module\r\n\r\n\
             {script_js}\r\n\
             --{boundary}--\r\n"
        );
        let resp = self
            .http
            .request(method, self.v4_url(path))
            .header(AUTHORIZATION, format!("Bearer {}", self.token))
            .header(
                CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(payload)
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await.unwrap();
        let parsed: Value = serde_json::from_slice(&bytes).unwrap_or_else(|err| {
            panic!(
                "expected JSON response from {path} (status={status}): {err}: {}",
                String::from_utf8_lossy(&bytes)
            )
        });
        (status, parsed)
    }

    async fn invoke_worker(
        &self,
        script: &str,
        method: reqwest::Method,
        path: &str,
    ) -> (u16, Value) {
        let resp = self
            .http
            .request(method, format!("{}{path}", self.origin))
            .header(HOST, format!("{script}.{}.localhost", self.account))
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await.unwrap();
        let parsed: Value = serde_json::from_slice(&bytes).unwrap_or_else(|err| {
            panic!(
                "expected JSON response from worker {script}{path} (status={status}): {err}: {}",
                String::from_utf8_lossy(&bytes)
            )
        });
        (status, parsed)
    }
}

fn assert_cf_error_envelope(body: &Value, context: &str) {
    assert_eq!(body["success"], false, "{context}: {body}");
    assert!(body["result"].is_null(), "{context}: {body}");
    assert!(
        body["messages"].is_array(),
        "{context}: messages must be array: {body}"
    );
    let errors = body["errors"]
        .as_array()
        .unwrap_or_else(|| panic!("{context}: errors must be array: {body}"));
    assert!(
        !errors.is_empty(),
        "{context}: errors must not be empty: {body}"
    );
    for entry in errors {
        assert!(
            entry["code"].as_u64().is_some(),
            "{context}: error code must be integer: {body}"
        );
        assert!(
            entry["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty()),
            "{context}: error message must be non-empty string: {body}"
        );
    }
}

async fn verify_cf_error_envelopes(ctx: &PortableClient) {
    // 1. Missing Authorization header -> 401 CF error envelope
    let unauth = ctx
        .http
        .get(ctx.v4_url("/workers/scripts"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status().as_u16(), 401);
    let unauth_body: Value = serde_json::from_slice(&unauth.bytes().await.unwrap()).unwrap();
    assert_cf_error_envelope(&unauth_body, "missing auth");

    // 2. Invalid Bearer token -> 401 CF error envelope
    let bad_auth = ctx
        .http
        .get(ctx.v4_url("/workers/scripts"))
        .header(AUTHORIZATION, "Bearer definitely-invalid-token")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_auth.status().as_u16(), 401);
    let bad_auth_body: Value = serde_json::from_slice(&bad_auth.bytes().await.unwrap()).unwrap();
    assert_cf_error_envelope(&bad_auth_body, "invalid bearer token");

    // 3. Missing Worker script -> 404 CF error envelope with code 10007
    let (status, missing_worker) = ctx
        .v4_json(
            reqwest::Method::GET,
            "/workers/scripts/does-not-exist",
            None,
        )
        .await;
    assert_eq!(status, 404, "{missing_worker}");
    assert_cf_error_envelope(&missing_worker, "missing worker");
    assert_eq!(
        missing_worker["errors"][0]["code"], 10007,
        "{missing_worker}"
    );

    // 4. Missing Queue -> 404 CF error envelope
    let (status, missing_queue) = ctx
        .v4_json(
            reqwest::Method::GET,
            "/queues/00000000-0000-0000-0000-000000000000",
            None,
        )
        .await;
    assert_eq!(status, 404, "{missing_queue}");
    assert_cf_error_envelope(&missing_queue, "missing queue");

    // 5. Malformed JSON payload -> 400 CF error envelope
    let malformed = ctx
        .http
        .post(ctx.v4_url("/queues"))
        .header(AUTHORIZATION, format!("Bearer {}", ctx.token))
        .header(CONTENT_TYPE, "application/json")
        .body("{not-json")
        .send()
        .await
        .unwrap();
    assert_eq!(malformed.status().as_u16(), 400);
    let malformed_body: Value = serde_json::from_slice(&malformed.bytes().await.unwrap()).unwrap();
    assert_cf_error_envelope(&malformed_body, "malformed JSON");
}

async fn verify_worker_version_rollback(ctx: &PortableClient) {
    let script = "contract-rollback";
    let metadata = json!({
        "main_module": "index.js",
        "compatibility_date": COMPAT_DATE,
    });
    let v1_js = r#"export default { fetch() { return Response.json({ version: "v1" }); } };"#;
    let (status, uploaded) = ctx
        .upload_worker_multipart(
            reqwest::Method::PUT,
            &format!("/workers/scripts/{script}"),
            &metadata,
            v1_js,
        )
        .await;
    assert_eq!(status, 200, "v1 upload failed: {uploaded}");
    assert_eq!(uploaded["success"], true);

    let (status, deployments) = ctx
        .v4_json(
            reqwest::Method::GET,
            &format!("/workers/scripts/{script}/deployments"),
            None,
        )
        .await;
    assert_eq!(status, 200, "{deployments}");
    let v1_id = deployments["result"]["deployments"][0]["versions"][0]["version_id"]
        .as_str()
        .expect("v1 version_id")
        .to_owned();

    let (status, body) = ctx.invoke_worker(script, reqwest::Method::GET, "/").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["version"], "v1");

    // Upload v2 as an inactive version; active traffic must remain v1.
    let v2_js = r#"export default { fetch() { return Response.json({ version: "v2" }); } };"#;
    let (status, v2_uploaded) = ctx
        .upload_worker_multipart(
            reqwest::Method::POST,
            &format!("/workers/scripts/{script}/versions"),
            &metadata,
            v2_js,
        )
        .await;
    assert_eq!(status, 200, "v2 version upload failed: {v2_uploaded}");
    let v2_id = v2_uploaded["result"]["id"]
        .as_str()
        .expect("v2 version_id")
        .to_owned();
    assert_ne!(v1_id, v2_id);

    let (status, body) = ctx.invoke_worker(script, reqwest::Method::GET, "/").await;
    assert_eq!(status, 200);
    assert_eq!(
        body["version"], "v1",
        "uploading candidate version must not shift live traffic"
    );

    // Promote v2 to 100%.
    let (status, promoted) = ctx
        .v4_json(
            reqwest::Method::POST,
            &format!("/workers/scripts/{script}/deployments"),
            Some(json!({
                "strategy": "percentage",
                "versions": [{ "version_id": v2_id, "percentage": 100 }],
            })),
        )
        .await;
    assert_eq!(status, 200, "promote v2 failed: {promoted}");
    let (status, body) = ctx.invoke_worker(script, reqwest::Method::GET, "/").await;
    assert_eq!(status, 200);
    assert_eq!(body["version"], "v2");

    // Rollback to v1 by deploying v1_id again.
    let (status, rolled_back) = ctx
        .v4_json(
            reqwest::Method::POST,
            &format!("/workers/scripts/{script}/deployments"),
            Some(json!({
                "strategy": "percentage",
                "versions": [{ "version_id": v1_id, "percentage": 100 }],
                "annotations": { "workers/message": "portable contract rollback" },
            })),
        )
        .await;
    assert_eq!(status, 200, "rollback to v1 failed: {rolled_back}");
    let (status, body) = ctx.invoke_worker(script, reqwest::Method::GET, "/").await;
    assert_eq!(status, 200);
    assert_eq!(body["version"], "v1", "rollback must restore v1 serving");

    let (status, deployments) = ctx
        .v4_json(
            reqwest::Method::GET,
            &format!("/workers/scripts/{script}/deployments"),
            None,
        )
        .await;
    assert_eq!(status, 200, "{deployments}");
    assert_eq!(
        deployments["result"]["deployments"][0]["versions"][0]["version_id"], v1_id,
        "latest deployment must point to rolled-back v1: {deployments}"
    );
}

async fn verify_do_alarm(ctx: &PortableClient) {
    let script = "contract-alarm";
    let metadata = json!({
        "main_module": "index.js",
        "compatibility_date": COMPAT_DATE,
        "bindings": [
            {
                "type": "durable_object_namespace",
                "name": "ALARMS",
                "class_name": "AlarmObject"
            }
        ],
        "migrations": {
            "new_tag": "v1",
            "steps": [{ "new_sqlite_classes": ["AlarmObject"] }]
        }
    });
    let alarm_js = r#"
import { DurableObject } from "cloudflare:workers";

export class AlarmObject extends DurableObject {
  async fetch(request) {
    const url = new URL(request.url);
    if (url.pathname === "/schedule") {
      await this.ctx.storage.put("fired", 0);
      await this.ctx.storage.setAlarm(Date.now() + 200);
      return Response.json({ scheduled: true });
    }
    const fired = (await this.ctx.storage.get("fired")) ?? 0;
    const lastFiredAt = (await this.ctx.storage.get("lastFiredAt")) ?? 0;
    return Response.json({ fired, lastFiredAt });
  }

  async alarm() {
    const fired = ((await this.ctx.storage.get("fired")) ?? 0) + 1;
    await this.ctx.storage.put("fired", fired);
    await this.ctx.storage.put("lastFiredAt", Date.now());
  }
}

export default {
  async fetch(request, env) {
    const id = env.ALARMS.idFromName("singleton");
    return env.ALARMS.get(id).fetch(request);
  }
};
"#;
    let (status, uploaded) = ctx
        .upload_worker_multipart(
            reqwest::Method::PUT,
            &format!("/workers/scripts/{script}"),
            &metadata,
            alarm_js,
        )
        .await;
    assert_eq!(status, 200, "alarm worker upload failed: {uploaded}");

    let (status, scheduled) = ctx
        .invoke_worker(script, reqwest::Method::POST, "/schedule")
        .await;
    assert_eq!(status, 200, "alarm schedule failed: {scheduled}");
    assert_eq!(scheduled["scheduled"], true);

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (status, state) = ctx
            .invoke_worker(script, reqwest::Method::GET, "/state")
            .await;
        assert_eq!(status, 200, "alarm state query failed: {state}");
        if state["fired"].as_u64().unwrap_or(0) >= 1
            && state["lastFiredAt"].as_u64().unwrap_or(0) > 0
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "DO alarm did not fire within deadline: last state={state}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn verify_queue_consumer_and_dlq(ctx: &PortableClient) {
    let main_queue = "contract-main";
    let dlq_queue = "contract-dlq";
    let script = "contract-queue";

    let (status, dlq_created) = ctx
        .v4_json(
            reqwest::Method::POST,
            "/queues",
            Some(json!({ "queue_name": dlq_queue })),
        )
        .await;
    assert_eq!(status, 200, "dlq create failed: {dlq_created}");
    let dlq_id = dlq_created["result"]["queue_id"]
        .as_str()
        .expect("dlq queue_id")
        .to_owned();

    let (status, main_created) = ctx
        .v4_json(
            reqwest::Method::POST,
            "/queues",
            Some(json!({ "queue_name": main_queue })),
        )
        .await;
    assert_eq!(status, 200, "main queue create failed: {main_created}");
    let main_id = main_created["result"]["queue_id"]
        .as_str()
        .expect("main queue_id")
        .to_owned();

    let metadata = json!({
        "main_module": "index.js",
        "compatibility_date": COMPAT_DATE,
        "bindings": [
            {
                "type": "durable_object_namespace",
                "name": "LEDGER",
                "class_name": "QueueLedger"
            },
            {
                "type": "queue",
                "name": "MAIN_Q",
                "queue_name": main_queue
            }
        ],
        "migrations": {
            "new_tag": "v1",
            "steps": [{ "new_sqlite_classes": ["QueueLedger"] }]
        }
    });
    let queue_js = r#"
import { DurableObject } from "cloudflare:workers";

export class QueueLedger extends DurableObject {
  async fetch(request) {
    const url = new URL(request.url);
    if (request.method === "POST" && url.pathname === "/record") {
      const event = await request.json();
      const state = (await this.ctx.storage.get("ledger")) ?? {
        acked: [],
        retryAttempts: 0,
        dlq: []
      };
      if (event.kind === "ack") {
        state.acked.push(event.id);
      } else if (event.kind === "retry") {
        state.retryAttempts += 1;
      } else if (event.kind === "dlq") {
        state.dlq.push(event.id);
      }
      await this.ctx.storage.put("ledger", state);
      return Response.json(state);
    }
    const state = (await this.ctx.storage.get("ledger")) ?? {
      acked: [],
      retryAttempts: 0,
      dlq: []
    };
    return Response.json(state);
  }
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const stub = env.LEDGER.get(env.LEDGER.idFromName("singleton"));
    if (request.method === "POST" && url.pathname === "/enqueue") {
      await env.MAIN_Q.send({ kind: "ok", id: "msg-ok" });
      await env.MAIN_Q.send({ kind: "poison", id: "msg-dlq" });
      return Response.json({ enqueued: 2 });
    }
    return stub.fetch(new Request("https://ledger.internal/state"));
  },

  async queue(batch, env) {
    const stub = env.LEDGER.get(env.LEDGER.idFromName("singleton"));
    for (const message of batch.messages) {
      if (batch.queue === "contract-dlq") {
        await stub.fetch("https://ledger.internal/record", {
          method: "POST",
          body: JSON.stringify({ kind: "dlq", id: message.body.id })
        });
        message.ack();
        continue;
      }
      if (message.body.kind === "ok") {
        await stub.fetch("https://ledger.internal/record", {
          method: "POST",
          body: JSON.stringify({ kind: "ack", id: message.body.id })
        });
        message.ack();
      } else {
        await stub.fetch("https://ledger.internal/record", {
          method: "POST",
          body: JSON.stringify({ kind: "retry", id: message.body.id })
        });
        message.retry({ delaySeconds: 0 });
      }
    }
  }
};
"#;
    let (status, uploaded) = ctx
        .upload_worker_multipart(
            reqwest::Method::PUT,
            &format!("/workers/scripts/{script}"),
            &metadata,
            queue_js,
        )
        .await;
    assert_eq!(status, 200, "queue worker upload failed: {uploaded}");

    let (status, main_consumer) = ctx
        .v4_json(
            reqwest::Method::POST,
            &format!("/queues/{main_id}/consumers"),
            Some(json!({
                "type": "worker",
                "script_name": script,
                "dead_letter_queue": dlq_queue,
                "settings": {
                    "batch_size": 10,
                    "max_retries": 1,
                    "max_wait_time_ms": 0,
                    "retry_delay": 0
                }
            })),
        )
        .await;
    assert_eq!(status, 200, "main consumer create failed: {main_consumer}");
    assert_eq!(main_consumer["result"]["dead_letter_queue"], dlq_queue);

    let (status, dlq_consumer) = ctx
        .v4_json(
            reqwest::Method::POST,
            &format!("/queues/{dlq_id}/consumers"),
            Some(json!({
                "type": "worker",
                "script_name": script,
                "settings": {
                    "batch_size": 10,
                    "max_retries": 1,
                    "max_wait_time_ms": 0,
                    "retry_delay": 0
                }
            })),
        )
        .await;
    assert_eq!(status, 200, "dlq consumer create failed: {dlq_consumer}");

    let (status, enqueued) = ctx
        .invoke_worker(script, reqwest::Method::POST, "/enqueue")
        .await;
    assert_eq!(status, 200, "enqueue failed: {enqueued}");
    assert_eq!(enqueued["enqueued"], 2);

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (status, ledger) = ctx
            .invoke_worker(script, reqwest::Method::GET, "/ledger")
            .await;
        assert_eq!(status, 200, "ledger query failed: {ledger}");
        let acked = ledger["acked"].as_array().map_or(&[][..], Vec::as_slice);
        let dlq = ledger["dlq"].as_array().map_or(&[][..], Vec::as_slice);
        let retries = ledger["retryAttempts"].as_u64().unwrap_or(0);
        if acked.iter().any(|value| value == "msg-ok")
            && dlq.iter().any(|value| value == "msg-dlq")
            && retries >= 2
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "queue consumer + DLQ did not converge within deadline: ledger={ledger}"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}
