use super::*;
use open_compute_core::{ErrorCode, InstanceId, ResponseCacheConfig, WorkerId};
use std::collections::BTreeMap;
use tempfile::TempDir;

fn manager() -> (TempDir, CacheManager, InstanceId, WorkerId) {
    manager_with_config(ResponseCacheConfig::default())
}

fn manager_with_config(
    config: ResponseCacheConfig,
) -> (TempDir, CacheManager, InstanceId, WorkerId) {
    let temp = TempDir::new().unwrap();
    crate::fs::create_root_first_run(temp.path().join("data").as_path()).unwrap();
    crate::fs::create_dir_secure(&temp.path().join("data/cache")).unwrap();
    let account = InstanceId::generate();
    let worker = WorkerId::generate();
    let manager = CacheManager::open(&temp.path().join("data"), config).unwrap();
    (temp, manager, account, worker)
}

fn identity(account: InstanceId, worker: WorkerId, surface: CacheSurface) -> CacheIdentity {
    CacheIdentity {
        instance_id: account,
        worker_id: worker,
        surface,
        entrypoint: (surface == CacheSurface::Automatic).then(|| "default".to_owned()),
        version_scope: if surface == CacheSurface::Automatic {
            open_compute_core::VersionId::generate().to_string()
        } else {
            "shared".to_owned()
        },
        cache_name: (surface == CacheSurface::CacheApiNamed).then(|| "pages".to_owned()),
        canonical_url: "https://example.com/path?a=1&a=2".to_owned(),
        method: CacheMethod::Get,
    }
}

fn response(generation: u64, fresh: i64, swr: i64, sie: i64, tag: &str) -> CacheStoredResponse {
    CacheStoredResponse {
        status: 200,
        headers: vec![CacheHeader {
            name: "content-type".to_owned(),
            value: "text/plain".to_owned(),
        }],
        body: CacheBodyRef {
            sha256: "11".repeat(32),
            size: 4,
        },
        vary: vec!["accept-language".to_owned()],
        tags: vec![tag.to_owned()],
        fresh_until_ms: fresh,
        stale_while_revalidate_until_ms: swr,
        stale_if_error_until_ms: sie,
        generation,
    }
}

#[test]
fn default_named_worker_and_vary_identities_do_not_cross() {
    let (_temp, manager, account, worker) = manager();
    let engine = manager.engine(account, worker, 1).unwrap();
    let mut headers = BTreeMap::from([("accept-language".to_owned(), "en".to_owned())]);
    for (index, surface) in [CacheSurface::CacheApiDefault, CacheSurface::CacheApiNamed]
        .into_iter()
        .enumerate()
    {
        let key = identity(account, worker, surface);
        let fence = engine.prepare_put(&key).unwrap();
        engine
            .put(&CachePut {
                identity: key.clone(),
                request_headers: headers.clone(),
                response: response(index as u64 + 1, 1_000, 1_000, 1_000, "news"),
                expected_fence_generation: fence,
                refresh_token: None,
                now_ms: 10,
            })
            .unwrap();
        assert_eq!(
            engine.lookup(&key, &headers, 11).unwrap().status,
            CacheLookupStatus::Hit
        );
    }
    headers.insert("accept-language".to_owned(), "fr".to_owned());
    assert_eq!(
        engine
            .lookup(
                &identity(account, worker, CacheSurface::CacheApiDefault),
                &headers,
                11
            )
            .unwrap()
            .status,
        CacheLookupStatus::Miss
    );
    let other_worker = WorkerId::generate();
    let other = manager.engine(account, other_worker, 1).unwrap();
    assert_eq!(
        other
            .lookup(
                &identity(account, other_worker, CacheSurface::CacheApiDefault),
                &headers,
                11
            )
            .unwrap()
            .status,
        CacheLookupStatus::Miss
    );
    let other_account = InstanceId::generate();
    let other = manager.engine(other_account, worker, 1).unwrap();
    assert_eq!(
        other
            .lookup(
                &identity(other_account, worker, CacheSurface::CacheApiDefault),
                &headers,
                11
            )
            .unwrap()
            .status,
        CacheLookupStatus::Miss
    );
}

#[test]
fn automatic_cache_isolates_versions_unless_the_key_is_explicitly_shared() {
    let (_temp, manager, account, worker) = manager();
    let engine = manager.engine(account, worker, 1).unwrap();
    let headers = BTreeMap::from([("accept-language".to_owned(), "en".to_owned())]);
    let version_a = identity(account, worker, CacheSurface::Automatic);
    let mut version_b = version_a.clone();
    version_b.version_scope = open_compute_core::VersionId::generate().to_string();
    let fence = engine.prepare_put(&version_a).unwrap();
    engine
        .put(&CachePut {
            identity: version_a.clone(),
            request_headers: headers.clone(),
            response: response(1, 1_000, 1_000, 1_000, "release"),
            expected_fence_generation: fence,
            refresh_token: None,
            now_ms: 10,
        })
        .unwrap();
    assert_eq!(
        engine.lookup(&version_a, &headers, 11).unwrap().status,
        CacheLookupStatus::Hit
    );
    assert_eq!(
        engine.lookup(&version_b, &headers, 11).unwrap().status,
        CacheLookupStatus::Miss
    );

    let mut shared = version_a;
    shared.version_scope = "shared".to_owned();
    let fence = engine.prepare_put(&shared).unwrap();
    engine
        .put(&CachePut {
            identity: shared.clone(),
            request_headers: headers.clone(),
            response: response(1, 1_000, 1_000, 1_000, "release"),
            expected_fence_generation: fence,
            refresh_token: None,
            now_ms: 10,
        })
        .unwrap();
    assert_eq!(
        engine.lookup(&shared, &headers, 11).unwrap().status,
        CacheLookupStatus::Hit
    );
}

#[test]
fn stale_refresh_is_single_owner_and_purge_fences_late_commit() {
    let (_temp, manager, account, worker) = manager();
    let engine = manager.engine(account, worker, 1).unwrap();
    let key = identity(account, worker, CacheSurface::Automatic);
    let headers = BTreeMap::from([("accept-language".to_owned(), "en".to_owned())]);
    let fence = engine.prepare_put(&key).unwrap();
    engine
        .put(&CachePut {
            identity: key.clone(),
            request_headers: headers.clone(),
            response: response(1, 20, 200, 300, "news"),
            expected_fence_generation: fence,
            refresh_token: None,
            now_ms: 10,
        })
        .unwrap();
    let first = engine.lookup(&key, &headers, 30).unwrap();
    let second = engine.lookup(&key, &headers, 30).unwrap();
    assert_eq!(first.status, CacheLookupStatus::Updating);
    assert_eq!(second.status, CacheLookupStatus::Stale);
    assert!(first.refresh_token.is_some());
    assert_eq!(
        engine
            .purge(
                &CachePurge {
                    tags: vec!["news".to_owned()],
                    path_prefixes: Vec::new(),
                    purge_everything: false
                },
                35
            )
            .unwrap(),
        1
    );
    let error = engine
        .put(&CachePut {
            identity: key,
            request_headers: headers,
            response: response(2, 100, 200, 300, "news"),
            expected_fence_generation: fence,
            refresh_token: first.refresh_token,
            now_ms: 40,
        })
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::CacheResultUnknown);
}

#[test]
fn corrupt_identity_and_path_are_rejected_and_references_survive_reopen() {
    let (temp, manager, account, worker) = manager();
    let engine = manager.engine(account, worker, 1).unwrap();
    let key = identity(account, worker, CacheSurface::CacheApiDefault);
    let fence = engine.prepare_put(&key).unwrap();
    engine
        .put(&CachePut {
            identity: key,
            request_headers: BTreeMap::new(),
            response: CacheStoredResponse {
                vary: Vec::new(),
                ..response(1, 100, 100, 100, "tag")
            },
            expected_fence_generation: fence,
            refresh_token: None,
            now_ms: 2,
        })
        .unwrap();
    drop(engine);
    drop(manager);
    let reopened =
        CacheManager::open(&temp.path().join("data"), ResponseCacheConfig::default()).unwrap();
    let stats = reopened.worker_stats(account, worker, 3).unwrap();
    assert_eq!(stats.entries, 1);
    assert_eq!(stats.body_bytes, 4);
    assert!(stats.metadata_bytes > 0);
    assert_eq!(stats.open_databases, 0);
    assert_eq!(
        reopened.referenced_bodies().unwrap(),
        vec![CacheBodyRef {
            sha256: "11".repeat(32),
            size: 4
        }]
    );
    assert_eq!(reopened.purge_worker(account, worker, 4).unwrap(), 1);
    assert!(reopened.referenced_bodies().unwrap().is_empty());
    assert_eq!(
        reopened.worker_stats(account, worker, 5).unwrap().entries,
        0
    );
}

#[test]
fn schema_fingerprint_rejects_ddl_drift() {
    let (temp, manager, account, worker) = manager();
    let engine = manager.engine(account, worker, 1).unwrap();
    engine.verify().unwrap();
    let database = temp
        .path()
        .join("data/cache")
        .join(account.to_string())
        .join(worker.to_string())
        .join("cache.sqlite");
    let connection = rusqlite::Connection::open(database).unwrap();
    connection
        .execute_batch("DROP INDEX cache_entries_url;")
        .unwrap();
    drop(connection);
    assert_eq!(engine.verify().unwrap_err().code(), ErrorCode::CacheCorrupt);
}

#[test]
fn persisted_response_metadata_is_revalidated_before_use() {
    let (temp, manager, account, worker) = manager();
    let engine = manager.engine(account, worker, 1).unwrap();
    let key = identity(account, worker, CacheSurface::CacheApiDefault);
    let fence = engine.prepare_put(&key).unwrap();
    engine
        .put(&CachePut {
            identity: key.clone(),
            request_headers: BTreeMap::new(),
            response: CacheStoredResponse {
                vary: Vec::new(),
                ..response(1, 100, 100, 100, "tag")
            },
            expected_fence_generation: fence,
            refresh_token: None,
            now_ms: 2,
        })
        .unwrap();
    let database = temp
        .path()
        .join("data/cache")
        .join(account.to_string())
        .join(worker.to_string())
        .join("cache.sqlite");
    rusqlite::Connection::open(database)
        .unwrap()
        .execute(
            "UPDATE cache_entries SET body_sha256 = ?1",
            ["zz".repeat(32)],
        )
        .unwrap();
    assert_eq!(
        engine.lookup(&key, &BTreeMap::new(), 3).unwrap_err().code(),
        ErrorCode::CacheCorrupt
    );
}

#[test]
fn purge_canonicalizes_case_insensitive_tags_and_absolute_url_prefixes() {
    let (_temp, manager, account, worker) = manager();
    let engine = manager.engine(account, worker, 1).unwrap();
    let key = identity(account, worker, CacheSurface::CacheApiDefault);
    for generation in 1..=2 {
        let now = i64::try_from(generation * 20).unwrap();
        let fence = engine.prepare_put(&key).unwrap();
        engine
            .put(&CachePut {
                identity: key.clone(),
                request_headers: BTreeMap::new(),
                response: CacheStoredResponse {
                    vary: Vec::new(),
                    ..response(generation, now + 100, now + 100, now + 100, "news")
                },
                expected_fence_generation: fence,
                refresh_token: None,
                now_ms: now,
            })
            .unwrap();
        let purge = if generation == 1 {
            CachePurge {
                tags: vec![" NEWS ".to_owned()],
                path_prefixes: Vec::new(),
                purge_everything: false,
            }
        } else {
            CachePurge {
                tags: Vec::new(),
                path_prefixes: vec!["https://EXAMPLE.com:443/path".to_owned()],
                purge_everything: false,
            }
        };
        assert_eq!(engine.purge(&purge, now + 10).unwrap(), 1);
    }
}

#[test]
fn response_status_and_purge_tombstone_history_are_bounded() {
    let (temp, manager, account, worker) = manager();
    let engine = manager.engine(account, worker, 1).unwrap();
    let key = identity(account, worker, CacheSurface::CacheApiDefault);
    for status in [199, 600] {
        let fence = engine.prepare_put(&key).unwrap();
        let error = engine
            .put(&CachePut {
                identity: key.clone(),
                request_headers: BTreeMap::new(),
                response: CacheStoredResponse {
                    status,
                    vary: Vec::new(),
                    ..response(1, 100, 100, 100, "tag")
                },
                expected_fence_generation: fence,
                refresh_token: None,
                now_ms: 2,
            })
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::CacheProtocolError);
    }

    for now_ms in 3..=70 {
        engine
            .purge(
                &CachePurge {
                    purge_everything: true,
                    ..CachePurge::default()
                },
                now_ms,
            )
            .unwrap();
    }
    let database = temp
        .path()
        .join("data/cache")
        .join(account.to_string())
        .join(worker.to_string())
        .join("cache.sqlite");
    let retained: u64 = rusqlite::Connection::open(database)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM cache_tombstones", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(retained, 64);
}

#[test]
fn cache_identity_metadata_and_purge_validation_reject_every_ambiguous_shape() {
    let (temp, manager, account, worker) = manager();
    let engine = manager.engine(account, worker, 1).unwrap();
    let base = identity(account, worker, CacheSurface::Automatic);
    let mut encoded = serde_json::to_value(&base).unwrap();
    assert_eq!(encoded["instanceId"], account.to_string());
    assert!(encoded.get("accountId").is_none());
    let object = encoded.as_object_mut().unwrap();
    let instance = object.remove("instanceId").unwrap();
    object.insert("accountId".to_owned(), instance);
    assert!(serde_json::from_value::<CacheIdentity>(encoded).is_err());
    let mut invalid = Vec::new();
    for mutate in [
        |value: &mut CacheIdentity| value.canonical_url = "x".repeat(9_000),
        |value: &mut CacheIdentity| value.canonical_url = "not-a-url".to_owned(),
        |value: &mut CacheIdentity| value.canonical_url = "ftp://example.com/".to_owned(),
        |value: &mut CacheIdentity| {
            value.canonical_url = "https://example.com/#fragment".to_owned();
        },
        |value: &mut CacheIdentity| value.canonical_url = "https://EXAMPLE.com:443/path".to_owned(),
        |value: &mut CacheIdentity| value.entrypoint = None,
        |value: &mut CacheIdentity| value.entrypoint = Some("9bad".to_owned()),
        |value: &mut CacheIdentity| value.cache_name = Some("named".to_owned()),
        |value: &mut CacheIdentity| value.version_scope = "not-a-version".to_owned(),
    ] {
        let mut value = base.clone();
        mutate(&mut value);
        invalid.push(value);
    }
    let default = identity(account, worker, CacheSurface::CacheApiDefault);
    for mutate in [
        |value: &mut CacheIdentity| value.entrypoint = Some("default".to_owned()),
        |value: &mut CacheIdentity| value.cache_name = Some("named".to_owned()),
        |value: &mut CacheIdentity| value.version_scope = "not-shared".to_owned(),
    ] {
        let mut value = default.clone();
        mutate(&mut value);
        invalid.push(value);
    }
    let named = identity(account, worker, CacheSurface::CacheApiNamed);
    for mutate in [
        |value: &mut CacheIdentity| value.cache_name = None,
        |value: &mut CacheIdentity| value.cache_name = Some(String::new()),
        |value: &mut CacheIdentity| value.cache_name = Some("bad\nname".to_owned()),
        |value: &mut CacheIdentity| value.cache_name = Some("x".repeat(300)),
        |value: &mut CacheIdentity| value.entrypoint = Some("default".to_owned()),
        |value: &mut CacheIdentity| value.version_scope = "not-shared".to_owned(),
    ] {
        let mut value = named.clone();
        mutate(&mut value);
        invalid.push(value);
    }
    for value in invalid {
        assert_eq!(
            engine.prepare_put(&value).unwrap_err().code(),
            ErrorCode::CacheKeyInvalid
        );
    }

    let mut head = default.clone();
    head.method = CacheMethod::Head;
    assert_eq!(
        default.canonical_bytes().unwrap(),
        head.canonical_bytes().unwrap()
    );
    assert_eq!(default.base_hash().unwrap(), head.base_hash().unwrap());
    assert_eq!(CacheMethod::Head.key_class(), "GET");

    assert_eq!(
        engine
            .lookup(
                &default,
                &BTreeMap::from([("Bad-Header".to_owned(), "value".to_owned())]),
                1,
            )
            .unwrap_err()
            .code(),
        ErrorCode::CacheProtocolError
    );
    assert_eq!(
        engine
            .lookup(&default, &BTreeMap::new(), -1)
            .unwrap_err()
            .code(),
        ErrorCode::CacheProtocolError
    );
    assert_eq!(
        engine.stats(-1).unwrap_err().code(),
        ErrorCode::CacheProtocolError
    );
    assert_eq!(
        engine.delete(&base, &BTreeMap::new()).unwrap_err().code(),
        ErrorCode::CacheProtocolError
    );
    assert_eq!(
        engine.purge(&CachePurge::default(), 1).unwrap_err().code(),
        ErrorCode::CacheProtocolError
    );
    assert_eq!(
        engine
            .purge(
                &CachePurge {
                    path_prefixes: vec!["https://example.com/#fragment".to_owned()],
                    ..CachePurge::default()
                },
                1,
            )
            .unwrap_err()
            .code(),
        ErrorCode::CacheProtocolError
    );
    assert_eq!(
        engine
            .purge(
                &CachePurge {
                    path_prefixes: vec!["/path".to_owned(); 65],
                    ..CachePurge::default()
                },
                1,
            )
            .unwrap_err()
            .code(),
        ErrorCode::CacheProtocolError
    );
    assert_eq!(
        engine
            .purge(
                &CachePurge {
                    purge_everything: true,
                    ..CachePurge::default()
                },
                -1,
            )
            .unwrap_err()
            .code(),
        ErrorCode::CacheProtocolError
    );
    assert_eq!(
        CacheEngine::open_or_create(
            temp.path().join("negative.sqlite"),
            account,
            worker,
            -1,
            ResponseCacheConfig::default(),
        )
        .unwrap_err()
        .code(),
        ErrorCode::CacheProtocolError
    );
}

#[test]
fn cache_metadata_validators_cover_headers_vary_tags_and_deadlines() {
    use super::model::{
        canonical_url, corrupt, key_invalid, limit_error, protocol_error, validate_headers,
        validate_request_headers, validate_tags, validate_vary, vary_fingerprint,
    };

    let valid = vec![CacheHeader {
        name: "content-type".to_owned(),
        value: "text/plain".to_owned(),
    }];
    validate_headers(&valid, 128).unwrap();
    for header in [
        CacheHeader {
            name: String::new(),
            value: "x".to_owned(),
        },
        CacheHeader {
            name: "Bad".to_owned(),
            value: "x".to_owned(),
        },
        CacheHeader {
            name: "connection".to_owned(),
            value: "close".to_owned(),
        },
        CacheHeader {
            name: "x-open-compute-secret".to_owned(),
            value: "x".to_owned(),
        },
        CacheHeader {
            name: "content-type".to_owned(),
            value: "bad\rvalue".to_owned(),
        },
    ] {
        assert_eq!(
            validate_headers(&[header], 128).unwrap_err().code(),
            ErrorCode::CacheProtocolError
        );
    }
    assert_eq!(
        validate_headers(&valid, 1).unwrap_err().code(),
        ErrorCode::CacheLimitExceeded
    );
    validate_request_headers(
        &BTreeMap::from([("accept".to_owned(), "text/plain".to_owned())]),
        128,
    )
    .unwrap();

    validate_vary(&["accept".to_owned(), "accept-language".to_owned()]).unwrap();
    for vary in [
        vec!["*".to_owned()],
        vec![String::new()],
        vec!["Bad".to_owned()],
        vec!["accept".to_owned(), "accept".to_owned()],
    ] {
        assert_eq!(
            validate_vary(&vary).unwrap_err().code(),
            ErrorCode::CacheProtocolError
        );
    }
    assert_eq!(
        validate_vary(&vec!["x".to_owned(); 33]).unwrap_err().code(),
        ErrorCode::CacheLimitExceeded
    );

    validate_tags(&["news".to_owned(), "product".to_owned()], 2).unwrap();
    for tags in [
        vec![String::new()],
        vec!["NEWS".to_owned()],
        vec!["bad\ntag".to_owned()],
        vec!["news".to_owned(), "news".to_owned()],
    ] {
        assert_eq!(
            validate_tags(&tags, 8).unwrap_err().code(),
            ErrorCode::CacheProtocolError
        );
    }
    assert_eq!(
        validate_tags(&["a".to_owned(), "b".to_owned()], 1)
            .unwrap_err()
            .code(),
        ErrorCode::CacheLimitExceeded
    );

    let fingerprint = vary_fingerprint(
        &["accept".to_owned()],
        &BTreeMap::from([("accept".to_owned(), "text/plain".to_owned())]),
    );
    assert_ne!(
        fingerprint,
        vary_fingerprint(&["accept".to_owned()], &BTreeMap::new())
    );
    assert_eq!(
        canonical_url(url::Url::parse("HTTPS://EXAMPLE.COM:443/path#ignored").unwrap()).unwrap(),
        "https://example.com/path"
    );
    assert_eq!(key_invalid().code(), ErrorCode::CacheKeyInvalid);
    assert_eq!(protocol_error().code(), ErrorCode::CacheProtocolError);
    assert_eq!(limit_error().code(), ErrorCode::CacheLimitExceeded);
    assert_eq!(corrupt().code(), ErrorCode::CacheCorrupt);
}

#[test]
fn cache_path_enumeration_ignores_junk_and_rejects_identity_symlinks() {
    let (temp, manager, account, worker) = manager();
    drop(manager.engine(account, worker, 1).unwrap());
    drop(manager);
    let data = temp.path().join("data");
    let paths = CachePaths::open(&data).unwrap();
    assert_eq!(paths.root(), data.join("cache"));
    let worker_dir = paths.ensure_worker_dir(account, worker).unwrap();
    let database = paths.database_path(account, worker);
    std::fs::write(paths.root().join("junk-account"), b"junk").unwrap();
    std::fs::write(worker_dir.join("junk-worker"), b"junk").unwrap();
    let account_file = paths.root().join(InstanceId::generate().to_string());
    std::fs::write(&account_file, b"junk").unwrap();
    let account_dir = paths.root().join(account.to_string());
    let junk_worker = account_dir.join("junk-worker");
    std::fs::create_dir(&junk_worker).unwrap();
    let worker_file = account_dir.join(WorkerId::generate().to_string());
    std::fs::write(&worker_file, b"junk").unwrap();
    assert_eq!(paths.databases().unwrap(), vec![database.clone()]);
    std::fs::remove_file(account_file).unwrap();
    std::fs::remove_dir(junk_worker).unwrap();
    std::fs::remove_file(worker_file).unwrap();

    let linked_account = InstanceId::generate();
    let linked_account_path = paths.root().join(linked_account.to_string());
    crate::fs::create_dir_link_for_test(temp.path(), &linked_account_path);
    assert_eq!(
        paths.databases().unwrap_err().code(),
        ErrorCode::CacheCorrupt
    );
    crate::fs::remove_dir_link_for_test(&linked_account_path);

    let linked_worker = WorkerId::generate();
    let linked_worker_path = paths
        .root()
        .join(account.to_string())
        .join(linked_worker.to_string());
    crate::fs::create_dir_link_for_test(temp.path(), &linked_worker_path);
    assert_eq!(
        paths.databases().unwrap_err().code(),
        ErrorCode::CacheCorrupt
    );

    crate::fs::remove_dir_link_for_test(&linked_worker_path);
    std::fs::remove_dir_all(paths.root()).unwrap();
    assert_eq!(
        paths.databases().unwrap_err().code(),
        ErrorCode::CacheUnavailable
    );
}

#[test]
fn byte_quota_evicts_oldest_rows_after_variant_limit() {
    let config = ResponseCacheConfig {
        max_bytes_per_worker: 16,
        max_object_bytes: 16,
        max_variants_per_key: 2,
        ..ResponseCacheConfig::default()
    };
    let (_temp, manager, account, worker) = manager_with_config(config);
    let engine = manager.engine(account, worker, 1).unwrap();
    let key = identity(account, worker, CacheSurface::CacheApiDefault);
    let other = CacheIdentity {
        canonical_url: "https://example.com/other".to_owned(),
        ..key.clone()
    };
    let large = CacheIdentity {
        canonical_url: "https://example.com/large".to_owned(),
        ..key.clone()
    };
    let headers =
        |language: &str| BTreeMap::from([("accept-language".to_owned(), language.to_owned())]);
    let put = |key: &CacheIdentity, language, generation, now_ms, size| {
        let mut value = response(generation, 100, 100, 100, language);
        value.body.size = size;
        value.body.sha256 = format!("{generation:064x}");
        engine
            .put(&CachePut {
                identity: key.clone(),
                request_headers: headers(language),
                response: value,
                expected_fence_generation: engine.prepare_put(key).unwrap(),
                refresh_token: None,
                now_ms,
            })
            .unwrap();
    };
    let lookup = |key, language| engine.lookup(key, &headers(language), 10).unwrap();
    let stats = || {
        let stats = engine.stats(10).unwrap();
        (stats.entries, stats.body_bytes)
    };

    // Equal update times use insertion order as the tie breaker.
    put(&key, "en", 1, 2, 4);
    put(&key, "fr", 2, 2, 4);
    put(&other, "en", 3, 4, 4);
    assert_eq!(stats(), (3, 12));
    put(&key, "de", 4, 3, 4);
    assert_eq!(stats(), (3, 12));
    assert_eq!(lookup(&key, "en").status, CacheLookupStatus::Miss);
    assert_eq!(lookup(&key, "fr").response.unwrap().generation, 2);
    assert_eq!(lookup(&key, "de").response.unwrap().generation, 4);

    put(&large, "en", 5, 5, 10);
    assert_eq!(stats(), (2, 14));
    assert_eq!(lookup(&key, "fr").status, CacheLookupStatus::Miss);
    assert_eq!(lookup(&key, "de").status, CacheLookupStatus::Miss);
    assert_eq!(lookup(&other, "en").status, CacheLookupStatus::Hit);
    assert_eq!(lookup(&large, "en").status, CacheLookupStatus::Hit);
    let mut sizes = engine
        .referenced_bodies()
        .unwrap()
        .into_iter()
        .map(|body| body.size)
        .collect::<Vec<_>>();
    sizes.sort_unstable();
    assert_eq!(sizes, [4, 10]);
}

#[test]
fn refresh_generation_and_selective_purge_fence_staged_writes() {
    let (_temp, manager, account, worker) = manager();
    let engine = manager.engine(account, worker, 1).unwrap();
    let key = identity(account, worker, CacheSurface::Automatic);
    let headers = BTreeMap::from([("accept-language".to_owned(), "en".to_owned())]);
    let (fence, generation) = engine.prepare_put_generation(&key).unwrap();
    let mut write = CachePut {
        identity: key.clone(),
        request_headers: headers.clone(),
        response: response(generation, 10, 20, 30, "news"),
        expected_fence_generation: fence,
        refresh_token: None,
        now_ms: 2,
    };
    engine.put(&write).unwrap();
    let lease = engine.lookup(&key, &headers, 10).unwrap();
    assert_eq!(lease.status, CacheLookupStatus::Updating);
    write.refresh_token = Some(lease.refresh_token.unwrap());
    write.now_ms = 11;
    write.response = response(generation, 40, 50, 60, "news");
    assert_eq!(
        engine.put(&write).unwrap_err().code(),
        ErrorCode::CacheResultUnknown
    );
    assert_eq!(engine.stats(11).unwrap().active_refreshes, 1);

    let (unchanged_fence, next_generation) = engine.prepare_put_generation(&key).unwrap();
    assert_eq!(unchanged_fence, fence);
    write.response.generation = next_generation;
    engine.put(&write).unwrap();
    assert_eq!(engine.stats(11).unwrap().active_refreshes, 0);
    write.response.generation += 1;
    assert_eq!(
        engine.put(&write).unwrap_err().code(),
        ErrorCode::CacheResultUnknown
    );
    let stale = engine.lookup(&key, &headers, 50).unwrap();
    assert_eq!(stale.status, CacheLookupStatus::StaleIfError);
    assert_eq!(stale.response.unwrap().generation, next_generation);
    assert!(stale.refresh_token.is_none());
    assert_eq!(
        engine.lookup(&key, &headers, 60).unwrap().status,
        CacheLookupStatus::Expired
    );
    assert_eq!(
        engine.lookup(&key, &headers, 60).unwrap().status,
        CacheLookupStatus::Miss
    );
    assert!(engine.referenced_bodies().unwrap().is_empty());

    write.refresh_token = None;
    write.now_ms = 61;
    write.response = response(write.response.generation, 70, 80, 90, "news");
    engine.put(&write).unwrap();
    let survivor = CacheIdentity {
        canonical_url: "https://example.com/other".to_owned(),
        ..key.clone()
    };
    engine
        .put(&CachePut {
            identity: survivor.clone(),
            request_headers: headers.clone(),
            response: response(1, 70, 80, 90, "other"),
            expected_fence_generation: fence,
            refresh_token: None,
            now_ms: 61,
        })
        .unwrap();
    assert_eq!(
        engine
            .purge(
                &CachePurge {
                    tags: Vec::new(),
                    path_prefixes: vec!["/path".to_owned()],
                    purge_everything: false,
                },
                62
            )
            .unwrap(),
        1
    );
    write.now_ms = 63;
    assert_eq!(
        engine.put(&write).unwrap_err().code(),
        ErrorCode::CacheResultUnknown
    );
    let purged = engine.lookup(&key, &headers, 63).unwrap();
    assert_eq!(purged.fence_generation, fence + 1);
    assert_eq!(purged.status, CacheLookupStatus::Miss);
    assert_eq!(
        engine.lookup(&survivor, &headers, 63).unwrap().status,
        CacheLookupStatus::Hit
    );
}

#[test]
fn cache_lookup_rejects_corrupt_rows_and_authority() {
    let (temp, manager, account, worker) = manager();
    let engine = manager.engine(account, worker, 1).unwrap();
    let key = identity(account, worker, CacheSurface::CacheApiDefault);
    let headers = BTreeMap::from([("accept-language".to_owned(), "en".to_owned())]);
    engine
        .put(&CachePut {
            identity: key.clone(),
            request_headers: headers.clone(),
            response: response(1, 100, 100, 100, "tag"),
            expected_fence_generation: engine.prepare_put(&key).unwrap(),
            refresh_token: None,
            now_ms: 2,
        })
        .unwrap();

    let path = CachePaths::open(&temp.path().join("data"))
        .unwrap()
        .database_path(account, worker);
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch("PRAGMA ignore_check_constraints=ON; CREATE TEMP TABLE original AS SELECT * FROM cache_entries;").unwrap();
    for (field, value, code) in [
        ("identity_json", "X'7B7D'", ErrorCode::CacheCorrupt),
        ("vary_fingerprint", "X'00'", ErrorCode::CacheUnavailable),
        ("status", "65536", ErrorCode::CacheUnavailable),
        ("body_size", "-1", ErrorCode::CacheUnavailable),
        ("generation", "-1", ErrorCode::CacheUnavailable),
    ] {
        db.execute(&format!("UPDATE cache_entries SET {field} = {value}"), [])
            .unwrap();
        assert_eq!(
            engine.lookup(&key, &headers, 3).unwrap_err().code(),
            code,
            "{field}"
        );
        if field == "body_size" {
            assert_eq!(engine.verify().unwrap_err().code(), ErrorCode::CacheCorrupt);
        }
        let unchanged: bool = db
            .query_row(
                &format!("SELECT {field} = {value} FROM cache_entries"),
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(unchanged, "{field}");
        db.execute(
            &format!("UPDATE cache_entries SET {field} = (SELECT {field} FROM original)"),
            [],
        )
        .unwrap();
    }

    let foreign = CacheIdentity {
        worker_id: WorkerId::generate(),
        ..key.clone()
    };
    assert_eq!(
        engine.lookup(&foreign, &headers, 3).unwrap_err().code(),
        ErrorCode::CacheCorrupt
    );
    db.execute(
        "UPDATE cache_meta SET value=?1 WHERE key='worker_id'",
        [foreign.worker_id.to_string().into_bytes()],
    )
    .unwrap();
    assert_eq!(
        engine.lookup(&key, &headers, 3).unwrap_err().code(),
        ErrorCode::CacheCorrupt
    );
    db.execute(
        "UPDATE cache_meta SET value=?1 WHERE key='worker_id'",
        [worker.to_string().into_bytes()],
    )
    .unwrap();
    assert_eq!(
        engine.lookup(&key, &headers, 3).unwrap().status,
        CacheLookupStatus::Hit
    );

    db.execute_batch("DROP TABLE cache_tombstones").unwrap();
    assert_eq!(
        engine.lookup(&key, &headers, 3).unwrap_err().code(),
        ErrorCode::CacheCorrupt
    );
    let count: u64 = db
        .query_row("SELECT count(*) FROM cache_entries", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
}
