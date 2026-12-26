//! End-to-end real-daemon integration tests for cross-script Durable Object & Workflow bindings.
//!
//! Covers JS <-> JS and bidirectional JS <-> Python cross-script DO & Workflow invocation,
//! producer upgrades, caller rollbacks, DO SQLite + alarm execution, non-force delete &
//! DO class retirement protection, force-delete + same-name recreate isolation, and
//! cross-instance / wrong-owner rejection.

#![cfg(feature = "test-support")]

#[path = "python_support/mod.rs"]
mod python_support;

use python_support::PYTHON_SECRETS;
use python_support::capture::Capture;
use python_support::fixture::{Fixture, RequestTarget};
use serde_json::{Value, json};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const JS_DO_PRODUCER: &str = r#"
import { DurableObject } from "cloudflare:workers";

export class Counter extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    ctx.blockConcurrencyWhile(async () => {
      ctx.storage.sql.exec(
        "CREATE TABLE IF NOT EXISTS state (id INTEGER PRIMARY KEY, value INTEGER NOT NULL)"
      );
      ctx.storage.sql.exec("INSERT OR IGNORE INTO state VALUES (1, 0)");
      if ((await ctx.storage.get("alarms")) === undefined) {
        await ctx.storage.put("alarms", 0);
      }
    });
  }

  async read() {
    const row = this.ctx.storage.sql.exec("SELECT value FROM state WHERE id = 1").one();
    return {
      count: row.value,
      alarms: (await this.ctx.storage.get("alarms")) ?? 0,
      revision: this.env.REVISION,
      language: "javascript",
      id: this.ctx.id.toString(),
    };
  }

  async increment(amount = 1) {
    this.ctx.storage.sql.exec("UPDATE state SET value = value + ? WHERE id = 1", amount);
    return await this.read();
  }

  async arm(timestamp) {
    await this.ctx.storage.setAlarm(timestamp);
    return { armed: await this.ctx.storage.getAlarm() };
  }

  async alarm() {
    const current = (await this.ctx.storage.get("alarms")) ?? 0;
    await this.ctx.storage.put("alarms", current + 1);
  }

  async fetch(request) {
    const url = new URL(request.url);
    if (url.pathname === "/increment") {
      return Response.json(await this.increment(1));
    }
    if (url.pathname === "/read") {
      return Response.json(await this.read());
    }
    if (url.pathname === "/arm") {
      const at = Number(url.searchParams.get("at"));
      return Response.json(await this.arm(at));
    }
    const state = await this.read();
    return Response.json({
      ...state,
      method: request.method,
      body: await request.text(),
      header: request.headers.get("x-from"),
    });
  }
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const name = url.searchParams.get("name") || "shared";
    const stub = env.SELF_DO.getByName(name);
    if (url.pathname === "/increment") {
      return Response.json(await stub.increment(1));
    }
    if (url.pathname === "/read") {
      return Response.json(await stub.read());
    }
    return new Response("not found", { status: 404 });
  },
};
"#;

const JS_DO_CALLER: &str = r#"
export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const name = url.searchParams.get("name") || "shared";
    const stub = env.REMOTE_DO.getByName(name);
    if (url.pathname === "/increment") {
      const state = await stub.increment(1);
      return Response.json({ callerTag: env.CALLER_TAG, state });
    }
    if (url.pathname === "/read") {
      const state = await stub.read();
      return Response.json({ callerTag: env.CALLER_TAG, state });
    }
    if (url.pathname === "/arm") {
      const at = Number(url.searchParams.get("at"));
      const armed = await stub.arm(at);
      return Response.json({ callerTag: env.CALLER_TAG, armed });
    }
    if (url.pathname === "/fetch") {
      const response = await stub.fetch(
        new Request("http://object.example/echo?v=one&v=two", {
          method: "POST",
          body: "cross-body",
          headers: { "x-from": "caller" },
        })
      );
      return Response.json({
        callerTag: env.CALLER_TAG,
        status: response.status,
        body: await response.json(),
      });
    }
    return new Response("not found", { status: 404 });
  },
};
"#;

const JS_WF_PRODUCER: &str = r#"
import { WorkflowEntrypoint } from "cloudflare:workers";

export class Flow extends WorkflowEntrypoint {
  async run(event, step) {
    const prepared = await step.do("prepare", async () => {
      const value = (event.payload?.value ?? 0) + 1;
      return {
        value,
        revision: this.env.REVISION,
        language: "javascript",
      };
    });
    return { prepared, instanceId: event.instanceId };
  }
}

export default {
  async fetch(_request, env) {
    return Response.json({ revision: env.REVISION });
  },
};
"#;

const JS_WF_CALLER: &str = r#"
export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const id = url.searchParams.get("id") || "wf-1";
    if (url.pathname === "/create") {
      const instance = await env.REMOTE_WF.create({
        id,
        params: { mode: "normal", value: 42 },
      });
      return Response.json({ callerTag: env.CALLER_TAG, id: instance.id });
    }
    if (url.pathname === "/status") {
      const instance = await env.REMOTE_WF.get(id);
      const status = await instance.status();
      return Response.json({ callerTag: env.CALLER_TAG, status });
    }
    return new Response("not found", { status: 404 });
  },
};
"#;

fn js_multipart(
    source: &str,
    bindings: &[Value],
    exports: Option<Value>,
    migrations: Option<Value>,
) -> (String, Vec<u8>) {
    let mut metadata = json!({
        "main_module": "index.js",
        "compatibility_date": "2026-09-08",
        "compatibility_flags": [],
        "bindings": bindings,
    });
    if let Some(exports) = exports {
        metadata["exports"] = exports;
    }
    if let Some(migrations) = migrations {
        metadata["migrations"] = migrations;
    }
    let boundary = "i203-cross-script-boundary";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"metadata\"\r\nContent-Type: application/json\r\n\r\n{metadata}\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"index.js\"; filename=\"index.js\"\r\nContent-Type: application/javascript+module\r\n\r\n{source}\r\n\
         --{boundary}--\r\n"
    );
    (
        format!("multipart/form-data; boundary={boundary}"),
        body.into_bytes(),
    )
}

async fn upload_js_expect_status(
    fixture: &Fixture,
    script: &str,
    source: &str,
    bindings: &[Value],
    exports: Option<Value>,
    migrations: Option<Value>,
    expected_status: u16,
) -> Value {
    let (content_type, body) = js_multipart(source, bindings, exports, migrations);
    let (status, _, bytes, _) = fixture.upload_version(script, &content_type, body).await;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(
        status, expected_status,
        "unexpected upload status for {script}: body={value}"
    );
    value
}

async fn delete_script_status(fixture: &Fixture, script: &str, force: bool) -> (u16, Value) {
    let query = if force { "?force=true" } else { "" };
    let (status, _, bytes) = fixture
        .request(
            &format!(
                "/client/v4/accounts/{}/workers/scripts/{script}{query}",
                fixture.public_account
            ),
            "DELETE",
            "",
            Vec::new(),
            RequestTarget::Admin,
        )
        .await;
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

async fn wait_for_workflow_complete(
    fixture: &Fixture,
    caller_script: &str,
    id: &str,
    nested_status: bool,
) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let response = fixture
            .invoke(caller_script, &format!("/status?id={id}"))
            .await;
        let status = if nested_status {
            &response["status"]
        } else {
            &response
        };
        if status["status"] == "complete" {
            return response;
        }
        assert_ne!(
            status["status"], "errored",
            "workflow {id} errored unexpectedly: {response}"
        );
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for workflow {id}: last={response}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_for_do_alarm(fixture: &Fixture, caller_script: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let response = fixture.invoke(caller_script, "/read").await;
        if response["state"]["alarms"].as_u64().unwrap_or(0) >= 1 {
            return response;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for cross-script DO alarm: last={response}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn i203_cross_script_do_and_workflow_lifecycle_and_js_python_matrix() {
    let py_do_capture = Capture::load(
        "test/fixtures/python-durable-objects/active",
        "test/applications/python-durable-objects/src",
        &[],
    )
    .await;
    let py_wf_capture = Capture::load(
        "test/fixtures/python-workflows",
        "test/applications/python-workflows/src",
        &[],
    )
    .await;

    let mut fixture = Fixture::new(None).await;

    // ------------------------------------------------------------------
    // 1. Cross-script DO (JS -> JS): SQLite, alarm, upgrade, rollback,
    //    projection, retirement guard, delete guard, force-delete + recreate
    // ------------------------------------------------------------------
    let do_prod_v1 = fixture
        .upload_javascript(
            "do-producer",
            JS_DO_PRODUCER,
            &[
                json!({"name":"SELF_DO","type":"durable_object_namespace","class_name":"Counter"}),
                json!({"name":"REVISION","type":"plain_text","text":"prod-v1"}),
            ],
            Some(json!({
                "default": {"type": "worker"},
                "Counter": {"type": "durable-object", "storage": "sqlite"}
            })),
            None,
        )
        .await;
    fixture.promote("do-producer", &do_prod_v1).await;

    let do_caller_v1 = fixture
        .upload_javascript(
            "do-caller",
            JS_DO_CALLER,
            &[
                json!({"name":"REMOTE_DO","type":"durable_object_namespace","class_name":"Counter","script_name":"do-producer"}),
                json!({"name":"CALLER_TAG","type":"plain_text","text":"caller-v1"}),
            ],
            None,
            None,
        )
        .await;
    fixture.promote("do-caller", &do_caller_v1).await;

    // Verify v4 version projection includes script_name on cross-script DO binding.
    let projected_do = fixture
        .api(
            &format!("/workers/scripts/do-caller/versions/{do_caller_v1}"),
            "GET",
            None,
        )
        .await;
    let remote_do_binding = projected_do["resources"]["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "REMOTE_DO")
        .expect("REMOTE_DO binding must be projected");
    assert_eq!(remote_do_binding["type"], "durable_object_namespace");
    assert_eq!(remote_do_binding["class_name"], "Counter");
    assert_eq!(remote_do_binding["script_name"], "do-producer");

    // Cross-script DO SQLite state + alarm execution.
    let inc1 = fixture.invoke("do-caller", "/increment").await;
    assert_eq!(inc1["callerTag"], "caller-v1");
    assert_eq!(inc1["state"]["count"], 1);
    assert_eq!(inc1["state"]["revision"], "prod-v1");
    let inc2 = fixture.invoke("do-caller", "/increment").await;
    assert_eq!(inc2["state"]["count"], 2);

    let now_ms = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let due_ms = now_ms + 300;
    let armed = fixture
        .invoke("do-caller", &format!("/arm?at={due_ms}"))
        .await;
    assert_eq!(armed["armed"]["armed"], due_ms);
    let after_alarm = wait_for_do_alarm(&fixture, "do-caller").await;
    assert!(after_alarm["state"]["alarms"].as_u64().unwrap() >= 1);

    // Producer upgrade v1 -> v2: caller immediately executes producer v2 with preserved SQLite state.
    let do_prod_v2 = fixture
        .upload_javascript(
            "do-producer",
            JS_DO_PRODUCER,
            &[
                json!({"name":"SELF_DO","type":"durable_object_namespace","class_name":"Counter"}),
                json!({"name":"REVISION","type":"plain_text","text":"prod-v2"}),
            ],
            Some(json!({
                "default": {"type": "worker"},
                "Counter": {"type": "durable-object", "storage": "sqlite"}
            })),
            None,
        )
        .await;
    fixture.promote("do-producer", &do_prod_v2).await;
    let after_prod_upgrade = fixture.invoke("do-caller", "/increment").await;
    assert_eq!(after_prod_upgrade["callerTag"], "caller-v1");
    assert_eq!(after_prod_upgrade["state"]["revision"], "prod-v2");
    assert_eq!(after_prod_upgrade["state"]["count"], 3);

    // Caller upgrade & rollback: rolled-back caller v1 continues hitting producer v2.
    let do_caller_v2 = fixture
        .upload_javascript(
            "do-caller",
            JS_DO_CALLER,
            &[
                json!({"name":"REMOTE_DO","type":"durable_object_namespace","class_name":"Counter","script_name":"do-producer"}),
                json!({"name":"CALLER_TAG","type":"plain_text","text":"caller-v2"}),
            ],
            None,
            None,
        )
        .await;
    fixture.promote("do-caller", &do_caller_v2).await;
    let from_caller_v2 = fixture.invoke("do-caller", "/read").await;
    assert_eq!(from_caller_v2["callerTag"], "caller-v2");
    assert_eq!(from_caller_v2["state"]["revision"], "prod-v2");
    assert_eq!(from_caller_v2["state"]["count"], 3);

    fixture.promote("do-caller", &do_caller_v1).await;
    let after_caller_rollback = fixture.invoke("do-caller", "/increment").await;
    assert_eq!(after_caller_rollback["callerTag"], "caller-v1");
    assert_eq!(after_caller_rollback["state"]["revision"], "prod-v2");
    assert_eq!(after_caller_rollback["state"]["count"], 4);

    // Producer cannot retire Counter DO class while do-caller retains cross-script binding.
    upload_js_expect_status(
        &fixture,
        "do-producer",
        "export default { fetch() { return new Response('retired'); } };",
        &[],
        Some(json!({
            "default": {"type": "worker"},
            "Counter": {"type": "durable-object", "state": "deleted"}
        })),
        None,
        409,
    )
    .await;

    // Non-force delete of producer Worker is rejected (409) while do-caller binds it.
    let (delete_status, _) = delete_script_status(&fixture, "do-producer", false).await;
    assert_eq!(delete_status, 409);

    // Force-delete producer Worker succeeds; caller immediately fails closed.
    let (force_status, _) = delete_script_status(&fixture, "do-producer", true).await;
    assert_eq!(force_status, 200);
    let (stale_do_status, _, _) = fixture
        .request(
            "/read",
            "GET",
            "application/json",
            Vec::new(),
            RequestTarget::Worker("do-caller"),
        )
        .await;
    assert_ne!(stale_do_status, 200);

    // Recreate a brand-new Worker with the SAME name "do-producer"; old caller MUST NOT hijack it.
    let recreated_do_prod = fixture
        .upload_javascript(
            "do-producer",
            JS_DO_PRODUCER,
            &[
                json!({"name":"SELF_DO","type":"durable_object_namespace","class_name":"Counter"}),
                json!({"name":"REVISION","type":"plain_text","text":"recreated-v1"}),
            ],
            Some(json!({
                "default": {"type": "worker"},
                "Counter": {"type": "durable-object", "storage": "sqlite"}
            })),
            None,
        )
        .await;
    fixture.promote("do-producer", &recreated_do_prod).await;
    let recreated_direct = fixture.invoke("do-producer", "/increment").await;
    assert_eq!(recreated_direct["revision"], "recreated-v1");
    assert_eq!(recreated_direct["count"], 1);
    let (hijack_do_status, _, _) = fixture
        .request(
            "/read",
            "GET",
            "application/json",
            Vec::new(),
            RequestTarget::Worker("do-caller"),
        )
        .await;
    assert_ne!(
        hijack_do_status, 200,
        "stale cross-script DO binding must never hijack recreated same-name Worker"
    );

    // ------------------------------------------------------------------
    // 2. Cross-script Workflow (JS -> JS): create/get/complete, upgrade,
    //    rollback, projection, delete guard, force-delete + hijack block
    // ------------------------------------------------------------------
    let wf_prod_v1 = fixture
        .upload_javascript(
            "wf-producer",
            JS_WF_PRODUCER,
            &[
                json!({"name":"SELF_WF","type":"workflow","workflow_name":"cross-orders","class_name":"Flow"}),
                json!({"name":"REVISION","type":"plain_text","text":"wf-prod-v1"}),
            ],
            Some(json!({
                "default": {"type": "worker"},
                "Flow": {"type": "workflow", "name": "cross-orders"}
            })),
            None,
        )
        .await;
    fixture.promote("wf-producer", &wf_prod_v1).await;

    // Bind cross-script Workflow WITHOUT explicit class_name (resolved from target definition).
    let wf_caller_v1 = fixture
        .upload_javascript(
            "wf-caller",
            JS_WF_CALLER,
            &[
                json!({"name":"REMOTE_WF","type":"workflow","workflow_name":"cross-orders","script_name":"wf-producer"}),
                json!({"name":"CALLER_TAG","type":"plain_text","text":"wf-caller-v1"}),
            ],
            None,
            None,
        )
        .await;
    fixture.promote("wf-caller", &wf_caller_v1).await;

    let projected_wf = fixture
        .api(
            &format!("/workers/scripts/wf-caller/versions/{wf_caller_v1}"),
            "GET",
            None,
        )
        .await;
    let remote_wf_binding = projected_wf["resources"]["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "REMOTE_WF")
        .expect("REMOTE_WF binding must be projected");
    assert_eq!(remote_wf_binding["type"], "workflow");
    assert_eq!(remote_wf_binding["workflow_name"], "cross-orders");
    assert_eq!(remote_wf_binding["class_name"], "Flow");
    assert_eq!(remote_wf_binding["script_name"], "wf-producer");

    let created_v1 = fixture.invoke("wf-caller", "/create?id=order-v1").await;
    assert_eq!(created_v1["id"], "order-v1");
    let completed_v1 = wait_for_workflow_complete(&fixture, "wf-caller", "order-v1", true).await;
    assert_eq!(completed_v1["callerTag"], "wf-caller-v1");
    assert_eq!(
        completed_v1["status"]["output"]["prepared"]["revision"],
        "wf-prod-v1"
    );

    // Upgrade wf-producer v1 -> v2; wf-caller immediately runs v2 without redeployment.
    let wf_prod_v2 = fixture
        .upload_javascript(
            "wf-producer",
            JS_WF_PRODUCER,
            &[
                json!({"name":"SELF_WF","type":"workflow","workflow_name":"cross-orders","class_name":"Flow"}),
                json!({"name":"REVISION","type":"plain_text","text":"wf-prod-v2"}),
            ],
            Some(json!({
                "default": {"type": "worker"},
                "Flow": {"type": "workflow", "name": "cross-orders"}
            })),
            None,
        )
        .await;
    fixture.promote("wf-producer", &wf_prod_v2).await;

    fixture.invoke("wf-caller", "/create?id=order-v2").await;
    let completed_v2 = wait_for_workflow_complete(&fixture, "wf-caller", "order-v2", true).await;
    assert_eq!(
        completed_v2["status"]["output"]["prepared"]["revision"],
        "wf-prod-v2"
    );

    // Upgrade & rollback wf-caller -> rolled-back caller v1 still launches wf-prod-v2.
    let wf_caller_v2 = fixture
        .upload_javascript(
            "wf-caller",
            JS_WF_CALLER,
            &[
                json!({"name":"REMOTE_WF","type":"workflow","workflow_name":"cross-orders","script_name":"wf-producer"}),
                json!({"name":"CALLER_TAG","type":"plain_text","text":"wf-caller-v2"}),
            ],
            None,
            None,
        )
        .await;
    fixture.promote("wf-caller", &wf_caller_v2).await;
    fixture.promote("wf-caller", &wf_caller_v1).await;
    fixture
        .invoke("wf-caller", "/create?id=order-rollback")
        .await;
    let completed_rb =
        wait_for_workflow_complete(&fixture, "wf-caller", "order-rollback", true).await;
    assert_eq!(completed_rb["callerTag"], "wf-caller-v1");
    assert_eq!(
        completed_rb["status"]["output"]["prepared"]["revision"],
        "wf-prod-v2"
    );

    // Non-force delete of wf-producer is blocked (409) while wf-caller binds it.
    let (wf_del_status, _) = delete_script_status(&fixture, "wf-producer", false).await;
    assert_eq!(wf_del_status, 409);

    // Force-delete wf-producer succeeds; wf-caller fails closed.
    let (wf_force_status, _) = delete_script_status(&fixture, "wf-producer", true).await;
    assert_eq!(wf_force_status, 200);
    let (stale_wf_status, _, _) = fixture
        .request(
            "/create?id=order-after-delete",
            "GET",
            "application/json",
            Vec::new(),
            RequestTarget::Worker("wf-caller"),
        )
        .await;
    assert_ne!(stale_wf_status, 200);

    // Recreating a same-name "wf-producer" trying to claim "cross-orders" while the old
    // definition is retained is rejected (409) so it can never hijack wf-caller's binding.
    upload_js_expect_status(
        &fixture,
        "wf-producer",
        JS_WF_PRODUCER,
        &[
            json!({"name":"SELF_WF","type":"workflow","workflow_name":"cross-orders","class_name":"Flow"}),
            json!({"name":"REVISION","type":"plain_text","text":"wf-recreated"}),
        ],
        Some(json!({
            "default": {"type": "worker"},
            "Flow": {"type": "workflow", "name": "cross-orders"}
        })),
        None,
        409,
    )
    .await;

    // Cross-instance / foreign account ID upload rejection.
    let foreign_account = "00000000000000000000000000000001";
    let (ct, body) = js_multipart(
        JS_DO_CALLER,
        &[
            json!({"name":"REMOTE_DO","type":"durable_object_namespace","class_name":"Counter","script_name":"do-producer"}),
        ],
        None,
        None,
    );
    let (foreign_status, _, _) = fixture
        .request(
            &format!(
                "/client/v4/accounts/{foreign_account}/workers/scripts/foreign-caller?bindings_inherit=strict"
            ),
            "PUT",
            &ct,
            body,
            RequestTarget::Admin,
        )
        .await;
    assert!(matches!(foreign_status, 403 | 404));

    // ------------------------------------------------------------------
    // 3. Bidirectional JS <-> Python cross-script DO & Workflow matrix
    // ------------------------------------------------------------------
    // 3A. JS -> Python DO (with producer upgrade)
    let py_do_v1 = upload_python(
        &fixture,
        "py-do-producer",
        &py_do_capture,
        &[
            json!({"name":"OBJECTS","type":"durable_object_namespace","class_name":"Counter","script_name":"py-do-producer"}),
            json!({"name":"REVISION","type":"plain_text","text":"py-do-v1"}),
            json!({"name":"TOKEN","type":"secret_text","text":PYTHON_SECRETS[0]}),
        ],
        false,
    )
    .await;
    fixture.promote("py-do-producer", &py_do_v1).await;

    let js_calls_py_do = fixture
        .upload_javascript(
            "js-calls-py-do",
            JS_DO_CALLER,
            &[
                json!({"name":"REMOTE_DO","type":"durable_object_namespace","class_name":"Counter","script_name":"py-do-producer"}),
                json!({"name":"CALLER_TAG","type":"plain_text","text":"js-to-py"}),
            ],
            None,
            None,
        )
        .await;
    fixture.promote("js-calls-py-do", &js_calls_py_do).await;

    let js_py_inc1 = fixture.invoke("js-calls-py-do", "/increment").await;
    assert_eq!(js_py_inc1["callerTag"], "js-to-py");
    assert_eq!(js_py_inc1["state"]["count"], 1);
    assert_eq!(js_py_inc1["state"]["revision"], "py-do-v1");
    let js_py_fetch = fixture.invoke("js-calls-py-do", "/fetch").await;
    assert_eq!(js_py_fetch["status"], 201);
    assert_eq!(js_py_fetch["body"]["body"], "cross-body");
    assert_eq!(js_py_fetch["body"]["revision"], "py-do-v1");

    // Upgrade Python DO producer v1 -> v2; JS caller immediately hits py-do-v2 with preserved state.
    let py_do_v2 = upload_python(
        &fixture,
        "py-do-producer",
        &py_do_capture,
        &[
            json!({"name":"OBJECTS","type":"durable_object_namespace","class_name":"Counter","script_name":"py-do-producer"}),
            json!({"name":"REVISION","type":"plain_text","text":"py-do-v2"}),
            json!({"name":"TOKEN","type":"secret_text","text":PYTHON_SECRETS[1]}),
        ],
        false,
    )
    .await;
    fixture.promote("py-do-producer", &py_do_v2).await;
    let js_py_inc2 = fixture.invoke("js-calls-py-do", "/increment").await;
    assert_eq!(js_py_inc2["state"]["count"], 2);
    assert_eq!(js_py_inc2["state"]["revision"], "py-do-v2");

    // 3B. Python -> JS DO (reusing recreated "do-producer" JS DO)
    let py_calls_js_do = upload_python(
        &fixture,
        "py-calls-js-do",
        &py_do_capture,
        &[
            json!({"name":"OBJECTS","type":"durable_object_namespace","class_name":"Counter","script_name":"do-producer"}),
            json!({"name":"REVISION","type":"plain_text","text":"py-caller"}),
            json!({"name":"TOKEN","type":"secret_text","text":PYTHON_SECRETS[0]}),
        ],
        true,
    )
    .await;
    fixture.promote("py-calls-js-do", &py_calls_js_do).await;
    let py_js_inc = fixture.invoke("py-calls-js-do", "/increment").await;
    assert_eq!(py_js_inc["language"], "javascript");
    assert_eq!(py_js_inc["revision"], "recreated-v1");
    assert_eq!(py_js_inc["count"], 2);
    let js_observed = fixture.invoke("do-producer", "/read").await;
    assert_eq!(js_observed["count"], 2);

    // 3C. JS -> Python Workflow
    let kv = fixture
        .api(
            "/storage/kv/namespaces",
            "POST",
            Some(json!({"title":"i203-cross-wf-kv"})),
        )
        .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let py_wf_v1 = upload_python(
        &fixture,
        "py-wf-producer",
        &py_wf_capture,
        &[
            json!({"name":"KV","type":"kv_namespace","namespace_id":kv}),
            json!({"name":"FLOW","type":"workflow","workflow_name":"python-workflows-flow","class_name":"Flow","script_name":"py-wf-producer"}),
            json!({"name":"REVISION","type":"plain_text","text":"py-wf-v1"}),
            json!({"name":"TOKEN","type":"secret_text","text":PYTHON_SECRETS[0]}),
        ],
        false,
    )
    .await;
    fixture.promote("py-wf-producer", &py_wf_v1).await;

    let js_calls_py_wf = fixture
        .upload_javascript(
            "js-calls-py-wf",
            JS_WF_CALLER,
            &[
                json!({"name":"REMOTE_WF","type":"workflow","workflow_name":"python-workflows-flow","script_name":"py-wf-producer"}),
                json!({"name":"CALLER_TAG","type":"plain_text","text":"js-to-py-wf"}),
            ],
            None,
            None,
        )
        .await;
    fixture.promote("js-calls-py-wf", &js_calls_py_wf).await;
    fixture
        .invoke("js-calls-py-wf", "/create?id=js-to-py-wf-1")
        .await;
    let js_py_wf_done =
        wait_for_workflow_complete(&fixture, "js-calls-py-wf", "js-to-py-wf-1", true).await;
    assert_eq!(
        js_py_wf_done["status"]["output"]["prepared"]["revision"],
        "py-wf-v1"
    );
    assert_eq!(js_py_wf_done["status"]["output"]["prepared"]["value"], 43);

    // 3D. Python -> JS Workflow
    let js_wf_prod = fixture
        .upload_javascript(
            "js-wf-producer",
            JS_WF_PRODUCER,
            &[
                json!({"name":"SELF_WF","type":"workflow","workflow_name":"js-cross-flow","class_name":"Flow"}),
                json!({"name":"REVISION","type":"plain_text","text":"js-wf-v1"}),
            ],
            Some(json!({
                "default": {"type": "worker"},
                "Flow": {"type": "workflow", "name": "js-cross-flow"}
            })),
            None,
        )
        .await;
    fixture.promote("js-wf-producer", &js_wf_prod).await;

    let py_calls_js_wf = upload_python(
        &fixture,
        "py-calls-js-wf",
        &py_wf_capture,
        &[
            json!({"name":"KV","type":"kv_namespace","namespace_id":kv}),
            json!({"name":"FLOW","type":"workflow","workflow_name":"js-cross-flow","class_name":"Flow","script_name":"js-wf-producer"}),
            json!({"name":"REVISION","type":"plain_text","text":"py-caller"}),
            json!({"name":"TOKEN","type":"secret_text","text":PYTHON_SECRETS[0]}),
        ],
        true,
    )
    .await;
    fixture.promote("py-calls-js-wf", &py_calls_js_wf).await;
    fixture
        .invoke("py-calls-js-wf", "/create?id=py-to-js-wf-1")
        .await;
    let py_js_wf_done =
        wait_for_workflow_complete(&fixture, "py-calls-js-wf", "py-to-js-wf-1", false).await;
    assert_eq!(py_js_wf_done["output"]["prepared"]["revision"], "js-wf-v1");
    assert_eq!(
        py_js_wf_done["output"]["prepared"]["language"],
        "javascript"
    );

    fixture.process.stop().await;
}

async fn upload_python(
    fixture: &Fixture,
    script: &str,
    capture: &Capture,
    bindings: &[Value],
    caller_only_exports: bool,
) -> String {
    let mut payload = capture.render(bindings, None);
    if caller_only_exports {
        // Rewrite only the leading metadata JSON part so a cross-script Python caller does
        // not also claim local DO/Workflow exports; all captured SDK/app modules stay verbatim.
        let header = b"Content-Type: application/json\r\n\r\n";
        let start = payload
            .windows(header.len())
            .position(|window| window == header)
            .expect("metadata part header must exist")
            + header.len();
        let end_rel = payload[start..]
            .windows(2)
            .position(|window| window == b"\r\n")
            .expect("metadata part terminator must exist");
        let mut metadata: Value = serde_json::from_slice(&payload[start..start + end_rel]).unwrap();
        metadata["exports"] = json!({"default": {"type": "worker"}});
        let replaced = serde_json::to_vec(&metadata).unwrap();
        let mut rebuilt = Vec::with_capacity(payload.len());
        rebuilt.extend_from_slice(&payload[..start]);
        rebuilt.extend_from_slice(&replaced);
        rebuilt.extend_from_slice(&payload[start + end_rel..]);
        payload = rebuilt;
    }
    let (status, _, bytes, version) = fixture
        .upload_version(script, &Capture::content_type(), payload)
        .await;
    let response: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        status, 200,
        "Python upload failed for {script}: {}",
        response["errors"]
    );
    assert_eq!(response["success"], true);
    version.unwrap().to_string()
}
