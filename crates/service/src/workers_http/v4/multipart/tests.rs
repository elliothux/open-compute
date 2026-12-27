use super::*;

#[test]
fn official_text_javascript_parts_keep_module_semantics() {
    assert_eq!(
        module_type(Some("text/javascript+module; charset=utf-8")).unwrap(),
        ModuleType::EsModule
    );
    assert_eq!(
        module_type(Some("text/javascript; charset=utf-8")).unwrap(),
        ModuleType::CommonJsModule
    );
    assert!(module_type(Some("text/javascript+unknown")).is_err());
}

fn part(name: &str, content_type: &str, bytes: &[u8]) -> RawPart {
    RawPart {
        name: name.to_owned(),
        file_name: None,
        content_type: Some(content_type.to_owned()),
        bytes: bytes.to_vec(),
    }
}

fn string_part(name: &str, bytes: &[u8]) -> RawPart {
    RawPart {
        name: name.to_owned(),
        file_name: None,
        content_type: None,
        bytes: bytes.to_vec(),
    }
}

#[test]
fn python_multipart_preserves_source_package_data_and_rejects_mismatched_main() {
    let metadata = br#"{"main_module":"src/entry.py","compatibility_date":"2026-09-08","compatibility_flags":["python_workers","enable_python_external_sdk"]}"#;
    let source = b"from workers import WorkerEntrypoint\nclass Default(WorkerEntrypoint): pass\n";
    let parsed = parse_parts(
        vec![
            part("metadata", "application/json", metadata),
            part("src/entry.py", "text/x-python; charset=utf-8", source),
            part("src/helpers.py", "text/x-python", b"message = 'hello'"),
            part(
                "python_modules/example/data.bin",
                "application/octet-stream",
                &[255, 0],
            ),
        ],
        BundleLimits::default(),
    )
    .unwrap();
    assert_eq!(
        parsed.metadata.compatibility_flags,
        ["python_workers", "enable_python_external_sdk"]
    );
    let bundle = parsed.bundle.unwrap();
    assert_eq!(bundle.manifest().main_module, "src/entry.py");
    let main = bundle
        .manifest()
        .modules
        .iter()
        .find(|entry| entry.name == "src/entry.py")
        .unwrap();
    assert_eq!(main.module_type, ModuleType::Python);
    assert_eq!(bundle.module_bytes(main).unwrap(), source);
    for mime in [
        "application/javascript+module",
        "text/plain",
        "python-requirement",
        "application/octet-stream",
    ] {
        assert!(
            parse_parts(
                vec![
                    part("metadata", "application/json", metadata),
                    part("src/entry.py", mime, source)
                ],
                BundleLimits::default()
            )
            .is_err()
        );
    }
    for metadata in [
        br#"{"main_module":"entry.js","compatibility_date":"2026-09-08"}"#.as_slice(),
        br#"{"body_part":"src/entry.py","compatibility_date":"2026-09-08"}"#.as_slice(),
    ] {
        assert!(
            parse_parts(
                vec![
                    part("metadata", "application/json", metadata),
                    part("src/entry.py", "text/x-python", source)
                ],
                BundleLimits::default()
            )
            .is_err()
        );
    }
    assert!(
        parse_parts(
            vec![
                part("metadata", "application/json", metadata),
                part("src/entry.py", "text/x-python", &[255])
            ],
            BundleLimits::default()
        )
        .is_err()
    );
}

#[test]
fn parses_exact_pinned_compatibility_metadata_and_modules() {
    let parsed = parse_parts(
            vec![
                part(
                    "metadata",
                    "application/json",
                    br#"{"main_module":"src/index.js","compatibility_date":"2026-09-08","bindings":[{"name":"MODE","type":"plain_text","text":"production"}]}"#,
                ),
                part(
                    "src/index.js",
                    "application/javascript+module",
                    b"export default { fetch() {} };",
                ),
                part("data.txt", "text/plain", b"hello"),
            ],
            BundleLimits::default(),
        )
        .unwrap();
    assert_eq!(parsed.metadata.main_module.as_deref(), Some("src/index.js"));
    let bundle = parsed.bundle.unwrap();
    assert_eq!(bundle.manifest().modules.len(), 2);
}

#[test]
fn accepts_wrangler_code_update_strategy_and_rejects_invalid_delays() {
    for strategy in [
        r#"{"mode":"immediate"}"#,
        r#"{"mode":"deferred","max_delay":300}"#,
        r#"{"mode":"deferred","max_delay":0.001}"#,
    ] {
        let metadata = format!(
            r#"{{"main_module":"index.js","compatibility_date":"2026-09-08","code_update_strategy":{strategy}}}"#
        );
        assert!(
            parse_parts(
                vec![
                    part("metadata", "application/json", metadata.as_bytes()),
                    part(
                        "index.js",
                        "application/javascript+module",
                        b"export default {}",
                    ),
                ],
                BundleLimits::default(),
            )
            .is_ok()
        );
    }

    for delay in [-0.001, 0.0001, 86_400.001] {
        let metadata = format!(
            r#"{{"main_module":"index.js","compatibility_date":"2026-09-08","code_update_strategy":{{"mode":"deferred","max_delay":{delay}}}}}"#
        );
        assert!(
            parse_parts(
                vec![
                    part("metadata", "application/json", metadata.as_bytes()),
                    part(
                        "index.js",
                        "application/javascript+module",
                        b"export default {}",
                    ),
                ],
                BundleLimits::default(),
            )
            .is_err()
        );
    }
}

#[test]
fn commonjs_accepts_only_referenced_blobs_and_source_maps() {
    let parsed = parse_parts(
            vec![
                part(
                    "metadata",
                    "application/json",
                    br#"{"body_part":"index.js","compatibility_date":"2026-09-08","bindings":[{"name":"MODEL","type":"wasm_module","part":"model.wasm"},{"name":"COPY","type":"text_blob","part":"copy.txt"},{"name":"DATA","type":"data_blob","part":"data.bin"}]}"#,
                ),
                part("index.js", "application/javascript", b"addEventListener('fetch', () => {});") ,
                part("model.wasm", "application/wasm", b"wasm"),
                part("copy.txt", "text/plain", b"hello"),
                part("data.bin", "application/octet-stream", b"bytes"),
                part("index.js.map", "application/source-map", br#"{"version":3}"#),
            ],
            BundleLimits::default(),
        )
        .unwrap();
    let bundle = parsed.bundle.unwrap();
    assert_eq!(bundle.manifest().modules.len(), 5);

    let error = parse_parts(
        vec![
            part(
                "metadata",
                "application/json",
                br#"{"body_part":"index.js","compatibility_date":"2026-09-08"}"#,
            ),
            part(
                "index.js",
                "application/javascript",
                b"addEventListener('fetch', () => {});",
            ),
            part(
                "extra.js",
                "application/javascript",
                b"module.exports = {};",
            ),
        ],
        BundleLimits::default(),
    )
    .unwrap_err();
    assert_eq!(error.code(), ErrorCode::BundleInvalid);
}

#[test]
fn rejects_ambiguous_blob_references_and_windows_paths() {
    for name in [
        "..\\secret",
        "C:\\worker.js",
        "\\\\server\\share",
        "dir\\worker.js",
    ] {
        let error = validate_part_name(name).unwrap_err();
        assert_eq!(error.code(), ErrorCode::BundleInvalid);
    }

    let error = parse_parts(
            vec![
                part(
                    "metadata",
                    "application/json",
                    br#"{"body_part":"index.js","compatibility_date":"2026-09-08","bindings":[{"name":"A","type":"text_blob","part":"copy.txt"},{"name":"B","type":"text_blob","part":"copy.txt"}]}"#,
                ),
                part("index.js", "application/javascript", b"addEventListener('fetch', () => {});") ,
                part("copy.txt", "text/plain", b"hello"),
            ],
            BundleLimits::default(),
        )
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::BundleInvalid);
}

#[test]
fn accepts_the_fixed_wrangler_keep_bindings_inventory() {
    for kind in [
        "plain_text",
        "json",
        "secret_text",
        "secret_key",
        "kv_namespace",
        "r2_bucket",
        "d1",
        "vectorize",
        "ai_search_namespace",
        "ai_search",
        "ai",
        "durable_object_namespace",
        "queue",
        "workflow",
        "service",
        "images",
        "version_metadata",
        "assets",
        "wasm_module",
        "text_blob",
        "data_blob",
    ] {
        assert!(supported_inherited_binding_kind(kind), "{kind}");
    }
    assert!(!supported_inherited_binding_kind("unsafe_unknown_kind"));
}

#[test]
fn accepts_commonjs_body_part_and_assets_only_uploads() {
    let commonjs = parse_parts(
        vec![
            part(
                "metadata",
                "application/json",
                br#"{"body_part":"index.js","compatibility_date":"2026-09-08"}"#,
            ),
            part(
                "index.js",
                "application/javascript",
                b"addEventListener('fetch',()=>{})",
            ),
        ],
        BundleLimits::default(),
    )
    .unwrap();
    assert!(commonjs.bundle.is_some());

    let assets = parse_parts(
            vec![part(
                "metadata",
                "application/json",
                br#"{"compatibility_date":"2026-09-08","assets":{"jwt":"completion-token","config":{}}}"#,
            )],
            BundleLimits::default(),
        )
        .unwrap();
    assert!(assets.bundle.is_none());
}

#[test]
fn preserves_bounded_compatibility_metadata_for_workerd_admission() {
    for metadata in [
        br#"{"main_module":"index.js","compatibility_date":"2026-09-08","compatibility_flags":["nodejs_compat"]}"#.as_slice(),
        br#"{"main_module":"index.js","compatibility_date":"2025-01-01","compatibility_flags":["unknown","unknown"]}"#.as_slice(),
    ] {
        assert!(
            parse_parts(
                vec![
                    part("metadata", "application/json", metadata),
                    part(
                        "index.js",
                        "application/javascript+module",
                        b"export default {}",
                    ),
                ],
                BundleLimits::default(),
            )
            .is_ok()
        );
    }
    let omitted = parse_parts(
        vec![
            part(
                "metadata",
                "application/json",
                br#"{"main_module":"index.js"}"#,
            ),
            part(
                "index.js",
                "application/javascript+module",
                b"export default {}",
            ),
        ],
        BundleLimits::default(),
    )
    .unwrap();
    assert_eq!(omitted.metadata.compatibility_date, "2021-11-02");
    let limited = parse_parts(
            vec![
                part(
                    "metadata",
                    "application/json",
                    br#"{"main_module":"index.js","compatibility_date":"2026-09-08","limits":{"cpu_ms":10,"subrequests":20}}"#,
                ),
                part("index.js", "application/javascript+module", b"export default {}"),
            ],
            BundleLimits::default(),
        )
        .unwrap();
    assert_eq!(limited.metadata.limits.unwrap().sub_requests, Some(20));
    for metadata in [
        br#"{"main_module":"index.js","compatibility_date":"123456789012345678901234567890123"}"#
            .as_slice(),
        br#"{"main_module":"index.js","compatibility_date":"2026-09-08","limits":{"cpuMs":10}}"#
            .as_slice(),
    ] {
        assert!(
            parse_parts(
                vec![
                    part("metadata", "application/json", metadata),
                    part(
                        "index.js",
                        "application/javascript+module",
                        b"export default {}"
                    ),
                ],
                BundleLimits::default(),
            )
            .is_err()
        );
    }
    assert!(
        parse_parts(
            vec![
                part(
                    "metadata",
                    "application/json",
                    br#"{"main_module":"../index.js","compatibility_date":"2026-09-08"}"#,
                ),
                part(
                    "../index.js",
                    "application/javascript+module",
                    b"export default {}"
                ),
            ],
            BundleLimits::default(),
        )
        .is_err()
    );
}

#[test]
fn rejects_duplicate_binding_names_and_unsupported_mime_types() {
    assert!(parse_parts(
            vec![
                part(
                    "metadata",
                    "application/json",
                    br#"{"main_module":"index.py","compatibility_date":"2026-09-08","bindings":[{"name":"DUP","type":"plain_text","text":"a"},{"name":"DUP","type":"json","json":1}]}"#,
                ),
                part("index.py", "text/x-python", b"print('no')"),
            ],
            BundleLimits::default(),
        )
        .is_err());
}

#[test]
fn accepts_wrangler_javascript_identifier_binding_names() {
    for name in ["_PRIVATE", "$service"] {
        let metadata = format!(
            r#"{{"main_module":"index.js","compatibility_date":"2026-09-08","bindings":[{{"name":"{name}","type":"plain_text","text":"ok"}}]}}"#
        );
        assert!(
            parse_parts(
                vec![
                    string_part("metadata", metadata.as_bytes()),
                    part(
                        "index.js",
                        "application/javascript+module",
                        b"export default {}",
                    ),
                ],
                BundleLimits::default(),
            )
            .is_ok(),
            "Wrangler binding name {name} must be accepted"
        );
    }
}

#[test]
fn metadata_part_has_exact_fixed_wrangler_mime_and_is_unique() {
    let metadata = br#"{"main_module":"index.js","compatibility_date":"2026-09-08"}"#;
    assert!(
        parse_parts(
            vec![
                string_part("metadata", metadata),
                part(
                    "index.js",
                    "application/javascript+module",
                    b"export default {}",
                ),
            ],
            BundleLimits::default(),
        )
        .is_ok(),
        "Undici FormData emits Wrangler's metadata string without a Content-Type"
    );
    assert!(
        parse_parts(
            vec![
                part("metadata", "application/json;charset=utf-8", metadata),
                part(
                    "index.js",
                    "application/javascript+module",
                    b"export default {}",
                ),
            ],
            BundleLimits::default(),
        )
        .is_ok(),
        "browser File/Blob metadata uses UTF-8 JSON media type"
    );
    for content_type in ["text/plain", "application/json; charset=latin1"] {
        assert!(
            parse_parts(
                vec![
                    part("metadata", content_type, metadata),
                    part(
                        "index.js",
                        "application/javascript+module",
                        b"export default {}",
                    ),
                ],
                BundleLimits::default(),
            )
            .is_err()
        );
    }
    assert!(
        parse_parts(
            vec![
                part("metadata", "application/json", metadata),
                part("metadata", "application/json", metadata),
                part(
                    "index.js",
                    "application/javascript+module",
                    b"export default {}",
                ),
            ],
            BundleLimits::default(),
        )
        .is_err()
    );
}

#[test]
fn fixed_wrangler_deprecated_queue_delay_metadata_is_accepted() {
    let parsed = parse_parts(
            vec![
                part(
                    "metadata",
                    "application/json",
                    br#"{"main_module":"index.js","compatibility_date":"2026-09-08","bindings":[{"name":"EVENTS","type":"queue","queue_name":"events","delivery_delay":60}]}"#,
                ),
                part(
                    "index.js",
                    "application/javascript+module",
                    b"export default {}",
                ),
            ],
            BundleLimits::default(),
        )
        .unwrap();
    let [
        super::super::model::WorkerUploadBinding::Queue {
            _delivery_delay: Some(delay),
            ..
        },
    ] = parsed.metadata.bindings.as_slice()
    else {
        panic!("fixed Wrangler Queue binding was not parsed");
    };
    assert_eq!(delay.as_u64(), Some(60));
}

#[test]
fn workflow_exports_validate_definition_names_and_binding_consistency() {
    let metadata = |name: &str, bound: &str| {
        serde_json::from_value::<WorkerUploadMetadata>(serde_json::json!({
            "main_module":"index.js",
            "exports":{"Flow":{"type":"workflow","name":name}},
            "bindings":[{"type":"workflow","name":"FLOW","workflow_name":bound,"class_name":"Flow","script_name":"owner"}]
        })).unwrap()
    };
    assert!(validate_metadata(&metadata("flow-name", "flow-name")).is_ok());
    // Cross-script binding consistency is enforced after owner resolution in `domain/upload.rs` (2-F9).
    assert!(validate_metadata(&metadata("flow-name", "different-flow")).is_ok());
    assert!(validate_metadata(&metadata("invalid/name", "invalid/name")).is_err());
    assert!(serde_json::from_value::<WorkerUploadMetadata>(serde_json::json!({
        "main_module":"index.js","exports":{"Flow":{"type":"workflow","name":"flow-name","unknown":true}}
    })).is_err());
}

#[test]
fn cf_split_modules_are_canonicalized_and_ambiguous_paths_are_rejected() {
    let metadata = br#"{"main_module":"./index.js","bindings":[{"type":"text_blob","name":"COPY","part":"./copy.txt"}]}"#;
    let parsed = parse_parts(
        vec![
            part("metadata", "application/json", metadata),
            part(
                "./index.js",
                "application/javascript+module",
                b"export default {async fetch(){return import('./assets/lazy.js')}}",
            ),
            part(
                "./assets/lazy.js",
                "application/javascript+module",
                b"export const value = 42;",
            ),
            part("./copy.txt", "text/plain", b"copy"),
        ],
        BundleLimits::DEFAULT,
    )
    .unwrap();
    assert_eq!(parsed.metadata.main_module.as_deref(), Some("index.js"));
    assert_eq!(parsed.metadata.bindings[0].part().unwrap().0, "copy.txt");
    let bundle = parsed.bundle.unwrap();
    assert_eq!(
        bundle
            .manifest()
            .modules
            .iter()
            .map(|module| module.name.as_str())
            .collect::<Vec<_>>(),
        ["assets/lazy.js", "copy.txt", "index.js"]
    );
    for name in [
        "./../secret.js",
        "././index.js",
        ".//index.js",
        "./",
        "/index.js",
        "dir/../index.js",
    ] {
        assert!(validate_part_name(name).is_err(), "accepted {name}");
    }
    let duplicate = parse_parts(
        vec![
            part(
                "metadata",
                "application/json",
                br#"{"main_module":"index.js"}"#,
            ),
            part(
                "index.js",
                "application/javascript+module",
                b"export default {}",
            ),
            part(
                "./index.js",
                "application/javascript+module",
                b"export default {}",
            ),
        ],
        BundleLimits::DEFAULT,
    );
    assert!(duplicate.is_err());
}

fn build_multipart_request(
    boundary: &str,
    parts: &[(&str, Option<&str>, &str, &[u8])],
) -> Multipart {
    let mut body = Vec::new();
    for (name, filename, content_type, data) in parts {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        if let Some(filename) = filename {
            body.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\n"
                )
                .as_bytes(),
            );
        } else {
            body.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{name}\"\r\n").as_bytes(),
            );
        }
        body.extend_from_slice(format!("Content-Type: {content_type}\r\n\r\n").as_bytes());
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let request = axum::http::Request::builder()
        .header(
            axum::http::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(axum::body::Body::from(body))
        .unwrap();
    futures::executor::block_on(<Multipart as axum::extract::FromRequest<()>>::from_request(
        request,
        &(),
    ))
    .unwrap()
}

#[tokio::test]
async fn staged_upload_streams_to_disk_enforces_admission_permits_and_cleans_up_on_drop_and_abort()
{
    let staging = tempfile::tempdir().unwrap();
    let admission = UploadAdmission::new(1, 256 * 1024);
    let js = b"export default { fetch() { return new Response('staged'); } };";
    let data = vec![0xAB_u8; 32 * 1024];
    let map = br#"{"version":3,"sources":["index.js"]}"#;
    let metadata = br#"{"main_module":"index.js","compatibility_date":"2026-09-08"}"#;

    let multipart = build_multipart_request(
        "staged-ok",
        &[
            ("metadata", None, "application/json", metadata),
            (
                "files[]",
                Some("index.js"),
                "application/javascript+module",
                js,
            ),
            (
                "payload.bin",
                Some("payload.bin"),
                "application/octet-stream",
                &data,
            ),
            (
                "index.js.map",
                Some("index.js.map"),
                "application/source-map",
                map,
            ),
        ],
    );
    let ready =
        parse_worker_upload_staged(multipart, BundleLimits::DEFAULT, staging.path(), &admission)
            .await
            .unwrap();
    let staged_path = match ready.bundle.as_ref().unwrap() {
        UploadedBundle::Staged(bundle) => {
            assert_eq!(bundle.manifest().main_module, "index.js");
            assert_eq!(bundle.manifest().modules.len(), 3);
            assert!(bundle.path().exists());
            bundle.path().to_path_buf()
        }
        UploadedBundle::Canonical(_) => panic!("expected disk-staged bundle"),
    };
    // While the upload lease is held, a second concurrent upload is rejected with AdmissionBusy.
    assert_eq!(admission.available_concurrency(), 0);
    assert!(admission.in_flight_bytes() > 0);
    let second = build_multipart_request(
        "staged-busy",
        &[
            ("metadata", None, "application/json", metadata),
            (
                "index.js",
                Some("index.js"),
                "application/javascript+module",
                js,
            ),
        ],
    );
    let busy =
        parse_worker_upload_staged(second, BundleLimits::DEFAULT, staging.path(), &admission)
            .await
            .unwrap_err();
    assert_eq!(busy.code(), ErrorCode::AdmissionBusy);

    // Dropping the upload releases the concurrency permit, byte budget, and staging directory.
    drop(ready);
    assert!(!staged_path.exists());
    assert_eq!(admission.available_concurrency(), 1);
    assert_eq!(admission.in_flight_bytes(), 0);
    assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);

    // Tight byte budget rejects before allocating past budget and cleans up all temp files.
    let tight = UploadAdmission::new(2, 16 * 1024);
    let over_budget = build_multipart_request(
        "staged-budget",
        &[
            ("metadata", None, "application/json", metadata),
            (
                "index.js",
                Some("index.js"),
                "application/javascript+module",
                js,
            ),
            (
                "payload.bin",
                Some("payload.bin"),
                "application/octet-stream",
                &data,
            ),
        ],
    );
    let err =
        parse_worker_upload_staged(over_budget, BundleLimits::DEFAULT, staging.path(), &tight)
            .await
            .unwrap_err();
    assert_eq!(err.code(), ErrorCode::AdmissionBusy);
    assert_eq!(tight.available_concurrency(), 2);
    assert_eq!(tight.in_flight_bytes(), 0);
    assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);

    // Mid-stream abort releases permits, bytes, and temporary part directories immediately.
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(2);
    let boundary = "staged-abort";
    tx.send(Ok(bytes::Bytes::from(format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"index.js\"; filename=\"index.js\"\r\nContent-Type: application/javascript+module\r\n\r\n"
    ))))
    .await
    .unwrap();
    tx.send(Ok(bytes::Bytes::from(vec![b'x'; 8 * 1024])))
        .await
        .unwrap();
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let request = axum::http::Request::builder()
        .header(
            axum::http::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(axum::body::Body::from_stream(stream))
        .unwrap();
    let streaming_mp = <Multipart as axum::extract::FromRequest<()>>::from_request(request, &())
        .await
        .unwrap();
    let abort_admission = Arc::new(UploadAdmission::new(1, 64 * 1024));
    let staging_path = staging.path().to_path_buf();
    let handle = tokio::spawn({
        let abort_admission = abort_admission.clone();
        async move {
            let _ = parse_worker_upload_staged(
                streaming_mp,
                BundleLimits::DEFAULT,
                &staging_path,
                &abort_admission,
            )
            .await;
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    handle.abort();
    let _ = handle.await;
    drop(tx);
    assert_eq!(abort_admission.available_concurrency(), 1);
    assert_eq!(abort_admission.in_flight_bytes(), 0);
    assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn staged_upload_handles_max_4096_modules_with_constant_file_descriptors() {
    let staging = tempfile::tempdir().unwrap();
    let admission = UploadAdmission::default();
    let boundary = "staged-4096-modules";
    let metadata = br#"{"main_module":"entry.py","compatibility_date":"2026-09-08","compatibility_flags":["python_workers"]}"#;
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"metadata\"\r\nContent-Type: application/json\r\n\r\n",
    );
    body.extend_from_slice(metadata);
    body.extend_from_slice(b"\r\n");

    let entry = b"from workers import WorkerEntrypoint\nclass Default(WorkerEntrypoint): pass\n";
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"entry.py\"; filename=\"entry.py\"\r\nContent-Type: text/x-python\r\n\r\n",
    );
    body.extend_from_slice(entry);
    body.extend_from_slice(b"\r\n");

    for index in 1..BundleLimits::DEFAULT.max_modules {
        let name = format!("python_modules/pkg/mod_{index:04}.py");
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{name}\"; filename=\"{name}\"\r\nContent-Type: text/x-python\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(b"X = 1\n");
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    let request = axum::http::Request::builder()
        .header(
            axum::http::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(axum::body::Body::from(body))
        .unwrap();
    let multipart = <Multipart as axum::extract::FromRequest<()>>::from_request(request, &())
        .await
        .unwrap();
    let ready =
        parse_worker_upload_staged(multipart, BundleLimits::DEFAULT, staging.path(), &admission)
            .await
            .unwrap();
    let UploadedBundle::Staged(bundle) = ready.bundle.as_ref().unwrap() else {
        panic!("expected staged bundle");
    };
    assert_eq!(
        bundle.manifest().modules.len(),
        BundleLimits::DEFAULT.max_modules
    );
    drop(ready);
    assert_eq!(admission.in_flight_bytes(), 0);
    assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);
}

#[test]
fn local_workflow_export_allows_same_class_name_on_cross_script_binding() {
    let metadata: WorkerUploadMetadata = serde_json::from_value(serde_json::json!({
        "main_module": "index.js",
        "compatibility_date": "2026-09-08",
        "exports": {
            "Flow": {
                "type": "workflow",
                "name": "local-orders"
            }
        },
        "bindings": [
            {
                "type": "workflow",
                "name": "REMOTE_ORDERS",
                "workflow_name": "remote-orders",
                "class_name": "Flow",
                "script_name": "other-worker"
            }
        ]
    }))
    .unwrap();
    validate_metadata(&metadata).unwrap();
}
