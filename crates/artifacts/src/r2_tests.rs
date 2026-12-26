use super::*;
use crate::ObjectRange;
use crate::client::{http_date_millis, millis_datetime, parse_content_range};
use crate::r2_codec::{canonical_custom_metadata, quote_etag, unquote_etag};
use crate::r2_model::{
    R2Checksums, R2EtagMatch, R2HttpMetadata, R2MultipartCreateOptions, R2SsecKey, R2StorageClass,
};
use open_compute_core::InstanceId;
use std::collections::BTreeMap;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;

#[path = "r2_tests/http_metadata.rs"]
mod http_metadata;

fn locator() -> R2BucketLocator {
    let resource_id = ResourceId::generate();
    let physical_prefix = format!("tenant/r2/v1/{resource_id}/");
    R2BucketLocator {
        resource_id,
        object_prefix: format!("{physical_prefix}objects/"),
        physical_prefix,
    }
}

#[test]
fn user_keys_are_not_normalized_and_use_cloudflare_limit() {
    let locator = locator();
    assert_eq!(locator.resource_id(), locator.resource_id);
    for key in [
        "", "/", ".", "..", "a//b", "a/./b", "a/../b", "%2F", "中文", "+", " a ",
    ] {
        assert_eq!(UserObjectKey::parse(key).unwrap().as_str(), key);
    }
    let exact = "x".repeat(crate::R2_MAX_KEY_BYTES);
    assert!(UserObjectKey::parse(&exact).is_ok());
    assert_eq!(
        UserObjectKey::parse(&(exact + "x")).unwrap_err().code(),
        ErrorCode::R2KeyTooLarge
    );
}

#[test]
fn condition_etag_and_metadata_are_strict() {
    assert_eq!(unquote_etag("\"abc\"").unwrap(), "abc");
    assert_eq!(quote_etag("abc").unwrap(), "\"abc\"");
    assert!(quote_etag("a\"b").is_err());

    let mut custom = BTreeMap::new();
    custom.insert("b".to_owned(), "2".to_owned());
    custom.insert("a".to_owned(), "1".to_owned());
    assert_eq!(
        canonical_custom_metadata(&custom).unwrap(),
        br#"{"a":"1","b":"2"}"#
    );
    custom.insert("large".to_owned(), "x".repeat(4096));
    assert_eq!(
        canonical_custom_metadata(&custom).unwrap_err().code(),
        ErrorCode::R2MetadataTooLarge
    );
}

#[test]
fn content_range_and_md5_file_are_exact() {
    assert_eq!(
        parse_content_range("bytes 2-5/9"),
        Some((ObjectRange { start: 2, end: 5 }, 9,))
    );
    assert!(parse_content_range("bytes */9").is_none());
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("value");
    std::fs::write(&path, b"hello").unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    #[cfg(windows)]
    open_compute_host::set_private_file_permissions(&path).unwrap();
    assert_eq!(
        hex::encode(md5_file(&path, 5).unwrap()),
        "5d41402abc4b2a76b9719d911017c592"
    );
    assert!(md5_file(&path, 4).is_err());
}

#[test]
fn exposed_checksums_match_cloudflare_md5_plus_requested_algorithm_semantics() {
    let computed = hash_bytes(b"x");
    assert_eq!(
        computed.exposed(None),
        R2Checksums {
            md5: Some(hex::encode(computed.md5)),
            ..R2Checksums::default()
        }
    );
    for (requested, expected) in [
        (
            R2ChecksumAlgorithm::Md5(computed.md5),
            R2Checksums {
                md5: Some(hex::encode(computed.md5)),
                ..R2Checksums::default()
            },
        ),
        (
            R2ChecksumAlgorithm::Sha1(computed.sha1.unwrap()),
            R2Checksums {
                md5: Some(hex::encode(computed.md5)),
                sha1: Some(hex::encode(computed.sha1.unwrap())),
                ..R2Checksums::default()
            },
        ),
        (
            R2ChecksumAlgorithm::Sha256(computed.sha256.unwrap()),
            R2Checksums {
                md5: Some(hex::encode(computed.md5)),
                sha256: Some(hex::encode(computed.sha256.unwrap())),
                ..R2Checksums::default()
            },
        ),
        (
            R2ChecksumAlgorithm::Sha384(computed.sha384.unwrap()),
            R2Checksums {
                md5: Some(hex::encode(computed.md5)),
                sha384: Some(hex::encode(computed.sha384.unwrap())),
                ..R2Checksums::default()
            },
        ),
        (
            R2ChecksumAlgorithm::Sha512(computed.sha512.unwrap()),
            R2Checksums {
                md5: Some(hex::encode(computed.md5)),
                sha512: Some(hex::encode(computed.sha512.unwrap())),
                ..R2Checksums::default()
            },
        ),
    ] {
        assert_eq!(computed.exposed(Some(&requested)), expected);
    }
}

#[test]
fn conditions_use_exact_etag_and_upload_time() {
    let meta = R2ObjectMetadata {
        key: "k".to_owned(),
        version: uuid::Uuid::now_v7().to_string(),
        size: 1,
        etag: "etag".to_owned(),
        http_etag: "\"etag\"".to_owned(),
        uploaded: 100,
        http_metadata: Some(R2HttpMetadata::default()),
        custom_metadata: Some(BTreeMap::new()),
        range: None,
        checksums: R2Checksums {
            md5: Some("00".repeat(16)),
            ..R2Checksums::default()
        },
        storage_class: "Standard".to_owned(),
        ssec_key_md5: None,
    };
    assert!(
        R2Condition {
            etag_matches: vec![R2EtagMatch::Strong {
                value: "etag".to_owned()
            }],
            uploaded_before: Some(100),
            uploaded_after: Some(99),
            ..R2Condition::default()
        }
        .matches_object(&meta.etag, meta.uploaded)
    );
    assert!(
        !R2Condition {
            etag_does_not_match: vec![R2EtagMatch::Strong {
                value: "etag".to_owned()
            }],
            ..R2Condition::default()
        }
        .matches_object(&meta.etag, meta.uploaded)
    );
    assert!(
        !R2Condition {
            etag_matches: vec![R2EtagMatch::Weak {
                value: "etag".to_owned()
            }],
            http_headers: true,
            ..R2Condition::default()
        }
        .matches_object(&meta.etag, meta.uploaded)
    );
    assert!(
        !R2Condition {
            etag_does_not_match: vec![R2EtagMatch::Weak {
                value: "etag".to_owned()
            }],
            http_headers: true,
            ..R2Condition::default()
        }
        .matches_object(&meta.etag, meta.uploaded)
    );
    assert!(
        R2Condition {
            etag_matches: vec![R2EtagMatch::Strong {
                value: "etag".to_owned()
            }],
            uploaded_before: Some(0),
            http_headers: true,
            ..R2Condition::default()
        }
        .matches_object(&meta.etag, meta.uploaded)
    );
    let header_none_match = R2Condition {
        etag_does_not_match: vec![R2EtagMatch::Strong {
            value: "different".to_owned(),
        }],
        uploaded_after: Some(1_000),
        http_headers: true,
        ..R2Condition::default()
    };
    assert!(header_none_match.matches_object(&meta.etag, meta.uploaded));
    assert!(header_none_match.matches_missing());
}

fn upload_source(path: std::path::PathBuf, bytes: &[u8]) -> R2UploadSource {
    #[cfg(unix)]
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    #[cfg(windows)]
    open_compute_host::set_private_file_permissions(&path).unwrap();
    R2UploadSource {
        path,
        length: u64::try_from(bytes.len()).unwrap(),
        checksums: hash_bytes(bytes),
        version: uuid::Uuid::now_v7().to_string(),
    }
}

#[tokio::test]
async fn typed_store_rejects_local_invalid_inputs_and_identity_collisions() {
    let mock = crate::MockS3::spawn("bucket").await;
    let config = open_compute_core::S3Config {
        endpoint: mock.endpoint.clone(),
        bucket: "bucket".to_owned(),
        ..open_compute_core::S3Config::default()
    };
    let credentials = crate::resolve_s3_credentials_with(
        &config,
        &crate::MapEnv::new()
            .with("S3_ACCESS_KEY_ID", "test-access")
            .with("S3_SECRET_ACCESS_KEY", "test-secret"),
    )
    .unwrap();
    let store =
        R2ObjectStore::new(ObjectBackend::connect_s3(&config, &credentials, 1024 * 1024).unwrap());
    let resource_id = ResourceId::generate();
    assert_eq!(
        store.locator(resource_id, "wrong").unwrap_err().code(),
        ErrorCode::ResourceInvariantViolation
    );
    let locator = store
        .locator(resource_id, &store.physical_prefix(resource_id))
        .unwrap();
    assert_eq!(
        store
            .ensure_identity(
                &locator,
                &R2BucketIdentity {
                    schema_version: 2,
                    instance_id: InstanceId::generate(),
                    resource_id,
                    created_at_ms: 1,
                },
            )
            .await
            .unwrap_err()
            .code(),
        ErrorCode::ResourceInvariantViolation
    );
    let identity = R2BucketIdentity {
        schema_version: 1,
        instance_id: InstanceId::generate(),
        resource_id,
        created_at_ms: 1,
    };
    store.ensure_identity(&locator, &identity).await.unwrap();
    let conflicting = R2BucketIdentity {
        instance_id: InstanceId::generate(),
        ..identity
    };
    assert_eq!(
        store
            .ensure_identity(&locator, &conflicting)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::R2PrefixCollision
    );

    let key = UserObjectKey::parse("key").unwrap();
    let missing = R2UploadSource {
        path: std::path::PathBuf::from("/definitely/missing/open-compute-r2"),
        length: 0,
        checksums: hash_bytes(b""),
        version: uuid::Uuid::now_v7().to_string(),
    };
    assert_eq!(
        store
            .put_file(&locator, &key, &missing, &R2PutOptions::default(), None)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::R2ProviderUnavailable
    );
    assert_eq!(
        md5_file(&missing.path, 0).unwrap_err().code(),
        ErrorCode::R2ProviderUnavailable
    );
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("body");
    std::fs::write(&path, b"body").unwrap();
    let valid = upload_source(path.clone(), b"body");
    let wrong_length = R2UploadSource {
        length: 3,
        ..R2UploadSource {
            path: path.clone(),
            length: valid.length,
            checksums: valid.checksums.clone(),
            version: valid.version.clone(),
        }
    };
    assert_eq!(
        store
            .put_file(
                &locator,
                &key,
                &wrong_length,
                &R2PutOptions::default(),
                None
            )
            .await
            .unwrap_err()
            .code(),
        ErrorCode::R2ObjectMetadataInvalid
    );
    let bad_version = R2UploadSource {
        path: path.clone(),
        length: valid.length,
        checksums: valid.checksums.clone(),
        version: "bad".to_owned(),
    };
    assert_eq!(
        store
            .put_file(&locator, &key, &bad_version, &R2PutOptions::default(), None)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::ResourceInvariantViolation
    );
    assert_eq!(
        store
            .put_file(
                &locator,
                &key,
                &valid,
                &R2PutOptions {
                    checksum: Some(R2ChecksumAlgorithm::Md5([0; 16])),
                    ..R2PutOptions::default()
                },
                None,
            )
            .await
            .unwrap_err()
            .code(),
        ErrorCode::R2ChecksumMismatch
    );
    let missing_object = store
        .put_file(
            &locator,
            &key,
            &valid,
            &R2PutOptions {
                only_if: Some(R2Condition {
                    uploaded_before: Some(1),
                    ..R2Condition::default()
                }),
                ..R2PutOptions::default()
            },
            None,
        )
        .await
        .unwrap();
    assert!(missing_object.is_none());
    assert_eq!(
        store.delete(&locator, &[]).await.unwrap_err().code(),
        ErrorCode::R2InvalidOptions
    );
    assert_eq!(
        store
            .delete(&locator, &vec![key.clone(); R2_MAX_DELETE_KEYS + 1])
            .await
            .unwrap_err()
            .code(),
        ErrorCode::R2InvalidOptions
    );
    assert_eq!(
        store
            .get(
                &locator,
                &key,
                Some(R2Range {
                    offset: Some(0),
                    length: Some(0),
                    suffix: None,
                }),
                None,
                None,
            )
            .await
            .unwrap_err()
            .code(),
        ErrorCode::R2InvalidOptions
    );

    for value in ["", "\"\"", "bad\n"] {
        assert_eq!(
            unquote_etag(value).unwrap_err().code(),
            ErrorCode::R2ObjectMetadataInvalid
        );
    }
    for value in ["bad", "bytes */9", "bytes 4-2/9", "bytes a-b/9"] {
        assert!(parse_content_range(value).is_none());
    }
    assert!(http_date_millis("Wed, 21 Oct 2015 07:28:00 GMT").is_some());
    assert!(http_date_millis("bad").is_none());
    assert!(millis_datetime(-1).to_millis().is_ok());
}

#[tokio::test]
async fn typed_store_round_trips_identity_object_range_list_and_delete() {
    let mock = crate::MockS3::spawn("bucket").await;
    let config = open_compute_core::S3Config {
        endpoint: mock.endpoint.clone(),
        bucket: "bucket".to_owned(),
        ..open_compute_core::S3Config::default()
    };
    let env = crate::MapEnv::new()
        .with("S3_ACCESS_KEY_ID", "test-access")
        .with("S3_SECRET_ACCESS_KEY", "test-secret");
    let credentials = crate::resolve_s3_credentials_with(&config, &env).unwrap();
    let client = ObjectBackend::connect_s3(&config, &credentials, 1024 * 1024).unwrap();
    let store = R2ObjectStore::new(client);
    let resource_id = ResourceId::generate();
    let locator = store
        .locator(resource_id, &store.physical_prefix(resource_id))
        .unwrap();
    let identity = R2BucketIdentity {
        schema_version: 1,
        instance_id: InstanceId::generate(),
        resource_id,
        created_at_ms: 10,
    };
    store.ensure_identity(&locator, &identity).await.unwrap();
    assert_eq!(store.read_identity(&locator).await.unwrap(), Some(identity));

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("upload");
    std::fs::write(&path, b"hello world").unwrap();
    let source = upload_source(path, b"hello world");
    let key = UserObjectKey::parse("folder/a + %.txt").unwrap();
    let mut custom = BTreeMap::new();
    custom.insert("作者".to_owned(), "Elliot".to_owned());
    let options = R2PutOptions {
        http_metadata: R2HttpMetadata {
            content_type: Some("text/plain; charset=utf-8".to_owned()),
            cache_control: Some("max-age=60".to_owned()),
            ..R2HttpMetadata::default()
        },
        custom_metadata: custom.clone(),
        checksum: Some(R2ChecksumAlgorithm::Md5(source.checksums.md5)),
        ..R2PutOptions::default()
    };
    let put = store
        .put_file(&locator, &key, &source, &options, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(put.key, key.as_str());
    assert_eq!(put.custom_metadata.as_ref(), Some(&custom));
    assert_eq!(
        put.http_metadata
            .as_ref()
            .and_then(|meta| meta.content_type.as_ref()),
        options.http_metadata.content_type.as_ref()
    );
    assert_eq!(put.size, 11);
    assert_eq!(
        store.head(&locator, &key, None).await.unwrap(),
        Some(put.clone())
    );

    let R2GetResult::Body(download) = store
        .get(
            &locator,
            &key,
            Some(R2Range {
                offset: Some(6),
                length: Some(5),
                suffix: None,
            }),
            None,
            None,
        )
        .await
        .unwrap()
    else {
        panic!("expected body")
    };
    assert_eq!(
        download.body.collect().await.unwrap().into_bytes(),
        &b"world"[..]
    );
    assert_eq!(download.metadata.range.unwrap().length, Some(5));

    let failed = R2Condition {
        etag_matches: vec![R2EtagMatch::Strong {
            value: "different".to_owned(),
        }],
        ..R2Condition::default()
    };
    assert!(matches!(
        store
            .get(&locator, &key, None, Some(&failed), None)
            .await
            .unwrap(),
        R2GetResult::Precondition(_)
    ));
    store
        .delete(&locator, std::slice::from_ref(&key))
        .await
        .unwrap();
    assert!(store.head(&locator, &key, None).await.unwrap().is_none());
    assert!(store.is_empty(&locator).await.unwrap());
    store.delete_identity(&locator).await.unwrap();
    assert!(store.read_identity(&locator).await.unwrap().is_none());
}

#[tokio::test]
async fn conditional_put_rechecks_the_original_condition_after_a_create_race() {
    let mock = crate::MockS3::spawn("bucket").await;
    let config = open_compute_core::S3Config {
        endpoint: mock.endpoint.clone(),
        bucket: "bucket".to_owned(),
        ..open_compute_core::S3Config::default()
    };
    let credentials = crate::resolve_s3_credentials_with(
        &config,
        &crate::MapEnv::new()
            .with("S3_ACCESS_KEY_ID", "test-access")
            .with("S3_SECRET_ACCESS_KEY", "test-secret"),
    )
    .unwrap();
    let store =
        R2ObjectStore::new(ObjectBackend::connect_s3(&config, &credentials, 1024 * 1024).unwrap());
    let resource_id = ResourceId::generate();
    let locator = store
        .locator(resource_id, &store.physical_prefix(resource_id))
        .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let key = UserObjectKey::parse("conditional").unwrap();
    let source_path = temp.path().join("source");
    std::fs::write(&source_path, b"source").unwrap();
    let competitor_etag = hex::encode(hash_bytes(b"competitor").md5);

    mock.race_next_conditional_put(b"competitor".to_vec());
    let excluded = store
        .put_file(
            &locator,
            &key,
            &upload_source(source_path.clone(), b"source"),
            &R2PutOptions {
                only_if: Some(R2Condition {
                    etag_does_not_match: vec![R2EtagMatch::Strong {
                        value: competitor_etag.clone(),
                    }],
                    ..R2Condition::default()
                }),
                ..R2PutOptions::default()
            },
            None,
        )
        .await
        .unwrap();
    assert!(excluded.is_none());
    assert_eq!(
        store
            .head(&locator, &key, None)
            .await
            .unwrap()
            .unwrap()
            .etag,
        competitor_etag
    );

    store
        .delete(&locator, std::slice::from_ref(&key))
        .await
        .unwrap();
    mock.race_next_conditional_put(b"different".to_vec());
    let admitted = store
        .put_file(
            &locator,
            &key,
            &upload_source(source_path, b"source"),
            &R2PutOptions {
                only_if: Some(R2Condition {
                    etag_does_not_match: vec![R2EtagMatch::Strong {
                        value: "not-the-raced-etag".to_owned(),
                    }],
                    ..R2Condition::default()
                }),
                ..R2PutOptions::default()
            },
            None,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(admitted.etag, hex::encode(hash_bytes(b"source").md5));
    let physical_key = store.object_key(&locator, &key);
    let puts = mock
        .recorded()
        .into_iter()
        .filter(|request| request.method == "PUT" && request.path.ends_with(&physical_key))
        .collect::<Vec<_>>();
    assert_eq!(
        puts.len(),
        3,
        "the excluded race stops after its create fence; the admitted race retries once"
    );
}

#[tokio::test]
async fn identical_user_keys_remain_isolated_between_logical_buckets() {
    let mock = crate::MockS3::spawn("bucket").await;
    let config = open_compute_core::S3Config {
        endpoint: mock.endpoint.clone(),
        bucket: "bucket".to_owned(),
        ..open_compute_core::S3Config::default()
    };
    let env = crate::MapEnv::new()
        .with("S3_ACCESS_KEY_ID", "test-access")
        .with("S3_SECRET_ACCESS_KEY", "test-secret");
    let credentials = crate::resolve_s3_credentials_with(&config, &env).unwrap();
    let store =
        R2ObjectStore::new(ObjectBackend::connect_s3(&config, &credentials, 1024 * 1024).unwrap());
    let first_id = ResourceId::generate();
    let second_id = ResourceId::generate();
    let first = store
        .locator(first_id, &store.physical_prefix(first_id))
        .unwrap();
    let second = store
        .locator(second_id, &store.physical_prefix(second_id))
        .unwrap();
    let key = "same/key";
    let temp = tempfile::tempdir().unwrap();

    for (locator, body) in [
        (&first, b"first".as_slice()),
        (&second, b"second".as_slice()),
    ] {
        let path = temp.path().join(locator.resource_id.to_string());
        std::fs::write(&path, body).unwrap();
        store
            .put_file(
                locator,
                &UserObjectKey::parse(key).unwrap(),
                &upload_source(path, body),
                &R2PutOptions::default(),
                None,
            )
            .await
            .unwrap()
            .unwrap();
    }

    for (locator, expected) in [
        (&first, b"first".as_slice()),
        (&second, b"second".as_slice()),
    ] {
        let R2GetResult::Body(object) = store
            .get(
                locator,
                &UserObjectKey::parse(key).unwrap(),
                None,
                None,
                None,
            )
            .await
            .unwrap()
        else {
            panic!("expected isolated object body")
        };
        assert_eq!(object.body.collect().await.unwrap().into_bytes(), expected);
    }
}

#[test]
fn on_demand_hash_file_computes_only_md5_and_requested_algorithm() {
    use crate::R2ChecksumKind;
    let temp = tempfile::tempdir().unwrap();
    for body in [b"".as_slice(), b"r2 on-demand checksum payload".as_slice()] {
        let path = temp.path().join(format!("payload-{}.bin", body.len()));
        std::fs::write(&path, body).unwrap();
        let all = hash_bytes(body);

        let default_only = hash_file(&path, body.len() as u64, None).unwrap();
        assert_eq!(default_only.md5, all.md5);
        assert!(default_only.sha1.is_none());
        assert!(default_only.sha256.is_none());
        assert!(default_only.sha384.is_none());
        assert!(default_only.sha512.is_none());

        let md5_only = hash_file(&path, body.len() as u64, Some(R2ChecksumKind::Md5)).unwrap();
        assert_eq!(md5_only, default_only);
        assert!(md5_only.matches(&R2ChecksumAlgorithm::Md5(all.md5)));
        assert!(!md5_only.has_algorithm(R2ChecksumKind::Sha256));

        let sha1 = hash_file(&path, body.len() as u64, Some(R2ChecksumKind::Sha1)).unwrap();
        assert_eq!(sha1.md5, all.md5);
        assert_eq!(sha1.sha1, all.sha1);
        assert!(sha1.sha256.is_none() && sha1.sha384.is_none() && sha1.sha512.is_none());

        let sha256 = hash_file(&path, body.len() as u64, Some(R2ChecksumKind::Sha256)).unwrap();
        assert_eq!(sha256.md5, all.md5);
        assert_eq!(sha256.sha256, all.sha256);
        assert!(sha256.sha1.is_none() && sha256.sha384.is_none() && sha256.sha512.is_none());

        let sha384 = hash_file(&path, body.len() as u64, Some(R2ChecksumKind::Sha384)).unwrap();
        assert_eq!(sha384.md5, all.md5);
        assert_eq!(sha384.sha384, all.sha384);
        assert!(sha384.sha1.is_none() && sha384.sha256.is_none() && sha384.sha512.is_none());

        let sha512 = hash_file(&path, body.len() as u64, Some(R2ChecksumKind::Sha512)).unwrap();
        assert_eq!(sha512.md5, all.md5);
        assert_eq!(sha512.sha512, all.sha512);
        assert!(sha512.sha1.is_none() && sha512.sha256.is_none() && sha512.sha384.is_none());
    }
}

#[tokio::test]
async fn on_demand_r2_put_round_trips_all_five_algorithms_and_empty_body_on_s3_and_local() {
    use crate::R2ChecksumKind;
    let mock = crate::MockS3::spawn("bucket").await;
    let s3_config = open_compute_core::S3Config {
        endpoint: mock.endpoint.clone(),
        bucket: "bucket".to_owned(),
        ..open_compute_core::S3Config::default()
    };
    let env = crate::MapEnv::new()
        .with("S3_ACCESS_KEY_ID", "test-access")
        .with("S3_SECRET_ACCESS_KEY", "test-secret");
    let credentials = crate::resolve_s3_credentials_with(&s3_config, &env).unwrap();
    let s3_store = R2ObjectStore::new(
        ObjectBackend::connect_s3(&s3_config, &credentials, 1024 * 1024).unwrap(),
    );

    let local_dir = tempfile::tempdir().unwrap();
    let local_config = open_compute_core::LocalObjectStorageConfig {
        path: local_dir.path().to_path_buf(),
        prefix: "system/".to_owned(),
        r2_prefix: "r2/".to_owned(),
        free_space_soft_bytes: 1,
        free_space_hard_bytes: 1,
        ..open_compute_core::LocalObjectStorageConfig::default()
    };
    let local_store = R2ObjectStore::new(
        ObjectBackend::open_local(&local_config, InstanceId::generate(), 1024 * 1024).unwrap(),
    );

    let staging = tempfile::tempdir().unwrap();
    for (backend_name, store) in [("s3", &s3_store), ("local", &local_store)] {
        let bucket_id = ResourceId::generate();
        let locator = store
            .locator(bucket_id, &store.physical_prefix(bucket_id))
            .unwrap();
        for (body_label, body) in [
            ("empty", b"".as_slice()),
            ("payload", b"on-demand-r2-body-0123456789".as_slice()),
        ] {
            let path = staging
                .path()
                .join(format!("{backend_name}-{body_label}.bin"));
            std::fs::write(&path, body).unwrap();
            let all = hash_bytes(body);
            let cases: Vec<(&str, Option<R2ChecksumAlgorithm>)> = vec![
                ("default", None),
                ("md5", Some(R2ChecksumAlgorithm::Md5(all.md5))),
                ("sha1", Some(R2ChecksumAlgorithm::Sha1(all.sha1.unwrap()))),
                (
                    "sha256",
                    Some(R2ChecksumAlgorithm::Sha256(all.sha256.unwrap())),
                ),
                (
                    "sha384",
                    Some(R2ChecksumAlgorithm::Sha384(all.sha384.unwrap())),
                ),
                (
                    "sha512",
                    Some(R2ChecksumAlgorithm::Sha512(all.sha512.unwrap())),
                ),
            ];
            for (label, requested) in cases {
                let computed = hash_file(
                    &path,
                    body.len() as u64,
                    requested.as_ref().map(R2ChecksumAlgorithm::kind),
                )
                .unwrap();
                let source = R2UploadSource {
                    path: path.clone(),
                    length: body.len() as u64,
                    checksums: computed.clone(),
                    version: uuid::Uuid::now_v7().hyphenated().to_string(),
                };
                let key = UserObjectKey::parse(&format!("{body_label}/{label}")).unwrap();
                let options = R2PutOptions {
                    checksum: requested.clone(),
                    ..R2PutOptions::default()
                };
                let written = store
                    .put_file(&locator, &key, &source, &options, None)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(written.etag, hex::encode(all.md5));
                assert_eq!(written.checksums, computed.exposed(requested.as_ref()));
                let head = store.head(&locator, &key, None).await.unwrap().unwrap();
                assert_eq!(head.etag, written.etag);
                assert_eq!(head.checksums, written.checksums);
                let R2GetResult::Body(download) =
                    store.get(&locator, &key, None, None, None).await.unwrap()
                else {
                    panic!("expected object body for {backend_name}/{body_label}/{label}");
                };
                assert_eq!(download.metadata.etag, written.etag);
                assert_eq!(download.metadata.checksums, written.checksums);
                assert_eq!(download.body.collect().await.unwrap().into_bytes(), body);
            }

            // Wrong checksum fails closed with R2ChecksumMismatch.
            let mut wrong_sha256 = all.sha256.unwrap();
            wrong_sha256[0] ^= 0xff;
            let computed =
                hash_file(&path, body.len() as u64, Some(R2ChecksumKind::Sha256)).unwrap();
            let bad_source = R2UploadSource {
                path: path.clone(),
                length: body.len() as u64,
                checksums: computed,
                version: uuid::Uuid::now_v7().hyphenated().to_string(),
            };
            let err = store
                .put_file(
                    &locator,
                    &UserObjectKey::parse(&format!("{body_label}/bad-sha256")).unwrap(),
                    &bad_source,
                    &R2PutOptions {
                        checksum: Some(R2ChecksumAlgorithm::Sha256(wrong_sha256)),
                        ..R2PutOptions::default()
                    },
                    None,
                )
                .await
                .unwrap_err();
            assert_eq!(err.code(), ErrorCode::R2ChecksumMismatch);

            // Missing requested SHA algorithm fails closed with ResourceInvariantViolation.
            let md5_only = hash_file(&path, body.len() as u64, None).unwrap();
            let unhashed_source = R2UploadSource {
                path,
                length: body.len() as u64,
                checksums: md5_only,
                version: uuid::Uuid::now_v7().hyphenated().to_string(),
            };
            let missing_err = store
                .put_file(
                    &locator,
                    &UserObjectKey::parse(&format!("{body_label}/missing-sha256")).unwrap(),
                    &unhashed_source,
                    &R2PutOptions {
                        checksum: Some(R2ChecksumAlgorithm::Sha256(all.sha256.unwrap())),
                        ..R2PutOptions::default()
                    },
                    None,
                )
                .await
                .unwrap_err();
            assert_eq!(missing_err.code(), ErrorCode::ResourceInvariantViolation);
        }
    }
}

#[path = "r2_tests/provider_multipart.rs"]
mod provider_multipart;
