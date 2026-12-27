use super::catalog::{CatalogSource, TemplateFilter};
use super::sync::{CatalogCachePaths, load_verified_catalog, sync_catalog_from_url};
use super::verify::test_keys::{sign_ed25519_base64, test_ed25519_keypair};
use super::{
    EMBEDDED_CATALOG_JSON, EMBEDDED_CATALOG_SIG, get_template, list_templates, load_active_catalog,
    materialize_embedded_template,
};
use axum::Router;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use std::sync::Arc;
use tokio::net::TcpListener;

#[test]
fn embedded_catalog_verifies_ed25519_offline_and_contains_three_starters() {
    let (catalog, source) = load_active_catalog(None).expect("embedded catalog must verify");
    assert_eq!(source, CatalogSource::Embedded);
    assert_eq!(catalog.catalog_version, 1);
    assert_eq!(catalog.templates.len(), 3);
    assert!(catalog.find("kv-counter").is_some());
    assert!(catalog.find("d1-tasks").is_some());
    assert!(catalog.find("r2-files").is_some());

    let listed = list_templates(
        None,
        None,
        false,
        &TemplateFilter {
            category: Some("database"),
            query: None,
            compatible_only: false,
        },
    )
    .unwrap();
    assert_eq!(listed.templates.len(), 1);
    assert_eq!(listed.templates[0].id, "d1-tasks");
    assert!(listed.templates[0].has_d1_migrations);

    let r2 = get_template(None, "r2-files", None, false).unwrap();
    assert_eq!(r2.bindings[0].name, "FILES");
}

#[test]
fn embedded_starter_templates_materialize_cleanly() {
    let (catalog, _) = load_active_catalog(None).expect("embedded catalog must verify");
    let temp = tempfile::tempdir().unwrap();
    for id in ["kv-counter", "d1-tasks", "r2-files"] {
        let entry = catalog.find(id).unwrap();
        let dir = temp.path().join(id);
        assert!(materialize_embedded_template(id, &entry.commit_oid, &dir).unwrap());
        assert!(dir.join("cloudflare.config.ts").is_file());
        assert!(dir.join("src/index.js").is_file());

        // Mismatched commit OID must NEVER materialize stale embedded files (5-F16).
        let mismatch_dir = temp.path().join(format!("{id}-mismatch"));
        assert!(
            !materialize_embedded_template(
                id,
                "ffffffffffffffffffffffffffffffffffffffff",
                &mismatch_dir
            )
            .unwrap()
        );
        assert!(!mismatch_dir.exists());
    }
    assert!(
        temp.path()
            .join("d1-tasks/migrations/0001_init.sql")
            .is_file()
    );
}

#[test]
fn tampered_embedded_catalog_is_rejected() {
    let (pub_key, pkcs8) = test_ed25519_keypair([7_u8; 32]);
    let mut tampered = EMBEDDED_CATALOG_JSON.to_vec();
    let sig = sign_ed25519_base64(&pkcs8, &tampered);
    assert!(load_verified_catalog(&tampered, &sig, &pub_key, None).is_ok());

    tampered[0] ^= 0x01;
    assert!(load_verified_catalog(&tampered, &sig, &pub_key, None).is_err());
    assert!(
        load_verified_catalog(EMBEDDED_CATALOG_JSON, EMBEDDED_CATALOG_SIG, &pub_key, None).is_err()
    );
}

#[tokio::test]
async fn sync_verifies_signature_etag_monotonicity_and_falls_back_on_tamper() {
    let (pub_key, pkcs8) = test_ed25519_keypair([42_u8; 32]);
    let v1_bytes = EMBEDDED_CATALOG_JSON.to_vec();
    let v1_sig = sign_ed25519_base64(&pkcs8, &v1_bytes);

    let mut v2_value: serde_json::Value = serde_json::from_slice(&v1_bytes).unwrap();
    v2_value["catalog_version"] = serde_json::json!(2);
    let v2_bytes = serde_json::to_vec_pretty(&v2_value).unwrap();
    let v2_sig = sign_ed25519_base64(&pkcs8, &v2_bytes);

    let mut v2_tampered = v2_bytes.clone();
    v2_tampered.push(b' ');

    let v2_bytes_arc = Arc::new(v2_bytes.clone());
    let v2_sig_arc = Arc::new(v2_sig.clone());
    let v2_tampered_arc = Arc::new(v2_tampered);
    let v1_bytes_arc = Arc::new(v1_bytes.clone());
    let v1_sig_arc = Arc::new(v1_sig.clone());

    let mut v3_value: serde_json::Value = serde_json::from_slice(&v1_bytes).unwrap();
    v3_value["catalog_version"] = serde_json::json!(3);
    let v3_bytes = serde_json::to_vec_pretty(&v3_value).unwrap();
    let v3_sig = sign_ed25519_base64(&pkcs8, &v3_bytes);
    let v3_bytes_arc = Arc::new(v3_bytes);
    let v3_sig_arc = Arc::new(v3_sig);

    let app = Router::new()
        .route(
            "/v2/catalog.json",
            get({
                let body = Arc::clone(&v2_bytes_arc);
                move |headers: HeaderMap| {
                    let body = Arc::clone(&body);
                    async move {
                        if headers
                            .get(header::IF_NONE_MATCH)
                            .and_then(|v| v.to_str().ok())
                            == Some("\"v2-etag\"")
                        {
                            return StatusCode::NOT_MODIFIED.into_response();
                        }
                        (
                            StatusCode::OK,
                            [(header::ETAG, "\"v2-etag\"")],
                            (*body).clone(),
                        )
                            .into_response()
                    }
                }
            }),
        )
        .route(
            "/v2/catalog.json.sig",
            get({
                let sig = Arc::clone(&v2_sig_arc);
                move || {
                    let sig = Arc::clone(&sig);
                    async move { (StatusCode::OK, (*sig).clone()) }
                }
            }),
        )
        .route(
            "/v3-no-etag/catalog.json",
            get({
                let body = Arc::clone(&v3_bytes_arc);
                move || {
                    let body = Arc::clone(&body);
                    async move { (StatusCode::OK, (*body).clone()) }
                }
            }),
        )
        .route(
            "/v3-no-etag/catalog.json.sig",
            get({
                let sig = Arc::clone(&v3_sig_arc);
                move || {
                    let sig = Arc::clone(&sig);
                    async move { (StatusCode::OK, (*sig).clone()) }
                }
            }),
        )
        .route(
            "/tampered/catalog.json",
            get({
                let body = Arc::clone(&v2_tampered_arc);
                move || {
                    let body = Arc::clone(&body);
                    async move { (StatusCode::OK, (*body).clone()) }
                }
            }),
        )
        .route(
            "/tampered/catalog.json.sig",
            get({
                let sig = Arc::clone(&v2_sig_arc);
                move || {
                    let sig = Arc::clone(&sig);
                    async move { (StatusCode::OK, (*sig).clone()) }
                }
            }),
        )
        .route(
            "/rollback/catalog.json",
            get({
                let body = Arc::clone(&v1_bytes_arc);
                move || {
                    let body = Arc::clone(&body);
                    async move { (StatusCode::OK, (*body).clone()) }
                }
            }),
        )
        .route(
            "/rollback/catalog.json.sig",
            get({
                let sig = Arc::clone(&v1_sig_arc);
                move || {
                    let sig = Arc::clone(&sig);
                    async move { (StatusCode::OK, (*sig).clone()) }
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let temp = tempfile::tempdir().unwrap();
    let cache = CatalogCachePaths::in_dir(temp.path());

    // 1. Tampered sync must fail verification and safely fall back to embedded v1.
    let tampered = sync_catalog_from_url(
        &format!("http://{addr}/tampered/catalog.json"),
        &v1_bytes,
        &v1_sig,
        &pub_key,
        &cache,
    )
    .await
    .unwrap();
    assert!(!tampered.synced);
    assert_eq!(tampered.source, CatalogSource::Embedded);
    assert_eq!(tampered.catalog_version, 1);
    assert_eq!(
        tampered.fallback_reason.as_deref(),
        Some("signature_verification_failed")
    );

    // 2. Valid v2 sync atomically swaps cache to v2 with ETag.
    let synced = sync_catalog_from_url(
        &format!("http://{addr}/v2/catalog.json"),
        &v1_bytes,
        &v1_sig,
        &pub_key,
        &cache,
    )
    .await
    .unwrap();
    assert!(synced.synced);
    assert_eq!(synced.source, CatalogSource::Synced);
    assert_eq!(synced.catalog_version, 2);
    assert_eq!(synced.etag.as_deref(), Some("\"v2-etag\""));

    // 3. Second sync hits 304 Not Modified cleanly.
    let not_modified = sync_catalog_from_url(
        &format!("http://{addr}/v2/catalog.json"),
        &v1_bytes,
        &v1_sig,
        &pub_key,
        &cache,
    )
    .await
    .unwrap();
    assert!(not_modified.synced);
    assert_eq!(not_modified.catalog_version, 2);

    // 4. Version rollback (v2 -> v1) is rejected while keeping synced v2 active.
    let rollback = sync_catalog_from_url(
        &format!("http://{addr}/rollback/catalog.json"),
        &v1_bytes,
        &v1_sig,
        &pub_key,
        &cache,
    )
    .await
    .unwrap();
    assert!(!rollback.synced);
    assert_eq!(rollback.source, CatalogSource::Synced);
    assert_eq!(rollback.catalog_version, 2);
    assert_eq!(
        rollback.fallback_reason.as_deref(),
        Some("catalog_version_rollback_rejected")
    );

    // 5. Offline / unreachable endpoint falls back cleanly without erroring out.
    let offline = sync_catalog_from_url(
        "http://127.0.0.1:1/catalog.json",
        &v1_bytes,
        &v1_sig,
        &pub_key,
        &cache,
    )
    .await
    .unwrap();
    assert!(!offline.synced);
    assert_eq!(offline.catalog_version, 2);

    // 6. Sync v3 without ETag atomically switches generation and clears stale v2 ETag (5-F20).
    let v3_synced = sync_catalog_from_url(
        &format!("http://{addr}/v3-no-etag/catalog.json"),
        &v1_bytes,
        &v1_sig,
        &pub_key,
        &cache,
    )
    .await
    .unwrap();
    assert!(v3_synced.synced);
    assert_eq!(v3_synced.catalog_version, 3);
    assert!(v3_synced.etag.is_none());
    assert!(cache.read_etag().is_none());
    let (loaded_v3, src_v3) =
        load_verified_catalog(&v1_bytes, &v1_sig, &pub_key, Some(&cache)).unwrap();
    assert_eq!(src_v3, CatalogSource::Synced);
    assert_eq!(loaded_v3.catalog_version, 3);

    server.abort();
}
