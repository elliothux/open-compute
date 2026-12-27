use super::*;

#[tokio::test]
async fn r2_provider_preflight_verifies_required_capabilities_and_cleans_up() {
    let mock = crate::MockS3::spawn("bucket").await;
    mock.set_strict_multipart_minimum(true);
    let config = open_compute_core::S3Config {
        endpoint: mock.endpoint.clone(),
        bucket: "bucket".to_owned(),
        ..open_compute_core::S3Config::default()
    };
    let env = crate::MapEnv::new()
        .with("S3_ACCESS_KEY_ID", "test-access")
        .with("S3_SECRET_ACCESS_KEY", "test-secret");
    let credentials = crate::resolve_s3_credentials_with(&config, &env).unwrap();
    let client = ObjectBackend::connect_s3(
        &config,
        &credentials,
        2 * crate::R2_MIN_MULTIPART_PART_BYTES,
    )
    .unwrap();
    let outcome = crate::preflight_r2(
        &client,
        InstanceId::generate(),
        open_compute_core::StartupId::generate(),
    )
    .await
    .unwrap_or_else(|error| panic!("{error:?}; requests: {:?}", mock.recorded()));
    assert_eq!(outcome.objects, 4);
    assert!(outcome.multi_delete);
    assert!(mock.keys().is_empty());
    let part_sizes = mock
        .recorded()
        .into_iter()
        .filter(|request| request.method == "PUT" && request.query.contains("partNumber="))
        .map(|request| request.body_len)
        .collect::<Vec<_>>();
    assert_eq!(
        part_sizes,
        vec![crate::R2_MIN_MULTIPART_PART_BYTES as usize, 6]
    );
}

#[tokio::test]
async fn strict_provider_rejects_an_undersized_non_final_part() {
    let mock = crate::MockS3::spawn("bucket").await;
    mock.set_strict_multipart_minimum(true);
    let config = open_compute_core::S3Config {
        endpoint: mock.endpoint.clone(),
        bucket: "bucket".to_owned(),
        ..open_compute_core::S3Config::default()
    };
    let env = crate::MapEnv::new()
        .with("S3_ACCESS_KEY_ID", "test-access")
        .with("S3_SECRET_ACCESS_KEY", "test-secret");
    let credentials = crate::resolve_s3_credentials_with(&config, &env).unwrap();
    let backend = ObjectBackend::connect_s3(&config, &credentials, 1024 * 1024).unwrap();
    let key = ObjectKey::new("strict-multipart").unwrap();
    let upload_id = backend
        .create_multipart(&key, ObjectMetadata::default(), None)
        .await
        .unwrap();
    let mut parts = Vec::new();
    for number in 1..=2 {
        parts.push(
            backend
                .upload_part(
                    &key,
                    &upload_id,
                    number,
                    crate::backend::ObjectSource::Bytes(bytes::Bytes::from_static(b"small")),
                    None,
                )
                .await
                .unwrap(),
        );
    }
    assert!(
        backend
            .complete_multipart(&key, &upload_id, &parts, None)
            .await
            .is_err()
    );
    backend.abort_multipart(&key, &upload_id).await.unwrap();
    assert_eq!(mock.multipart_upload_count(), 0);
}

#[tokio::test]
async fn typed_store_round_trips_ssec_storage_class_and_multipart() {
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
    store
        .ensure_identity(
            &locator,
            &R2BucketIdentity {
                schema_version: 1,
                instance_id: InstanceId::generate(),
                resource_id,
                created_at_ms: 1,
            },
        )
        .await
        .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let ia_path = temp.path().join("ia");
    std::fs::write(&ia_path, b"ia").unwrap();
    let ia_key = UserObjectKey::parse("a.bin").unwrap();
    let ia = store
        .put_file(
            &locator,
            &ia_key,
            &upload_source(ia_path, b"ia"),
            &R2PutOptions {
                storage_class: R2StorageClass::InfrequentAccess,
                checksum: Some(R2ChecksumAlgorithm::Sha256(
                    hash_bytes(b"ia").sha256.unwrap(),
                )),
                ..R2PutOptions::default()
            },
            None,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ia.storage_class, "InfrequentAccess");
    assert!(mock.recorded().iter().any(|request| {
        request.method == "PUT" && request.storage_class.as_deref() == Some("STANDARD_IA")
    }));

    let ssec = R2SsecKey::parse_hex(&"ab".repeat(32)).unwrap();
    let secret_path = temp.path().join("secret");
    std::fs::write(&secret_path, b"secret").unwrap();
    let secret_key = UserObjectKey::parse("z.bin").unwrap();
    let put = store
        .put_file(
            &locator,
            &secret_key,
            &upload_source(secret_path, b"secret"),
            &R2PutOptions {
                ssec: Some(ssec.clone()),
                ..R2PutOptions::default()
            },
            None,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(put.ssec_key_md5.is_some());
    assert_eq!(
        store
            .head(&locator, &secret_key, Some(&ssec))
            .await
            .unwrap()
            .unwrap()
            .ssec_key_md5,
        put.ssec_key_md5
    );
    assert_eq!(
        store
            .get(&locator, &secret_key, None, None, None)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::R2SsecInvalid
    );
    let R2GetResult::Body(download) = store
        .get(&locator, &secret_key, None, None, Some(&ssec))
        .await
        .unwrap()
    else {
        panic!("expected sse-c body")
    };
    assert_eq!(
        download.body.collect().await.unwrap().into_bytes(),
        &b"secret"[..]
    );
    let mpu_key = UserObjectKey::parse("mpu.bin").unwrap();
    let version = uuid::Uuid::now_v7().hyphenated().to_string();
    let upload_id = store
        .create_multipart_upload(
            &locator,
            &mpu_key,
            &version,
            &R2MultipartCreateOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .list_multipart_upload_ids(&locator, &mpu_key)
            .await
            .unwrap(),
        vec![upload_id.clone()]
    );
    let mut parts = Vec::new();
    let mut part_md5s = Vec::new();
    for (index, body) in [b"part-body".as_slice(), b"tail".as_slice()]
        .into_iter()
        .enumerate()
    {
        let part_path = temp.path().join(format!("part-{index}"));
        std::fs::write(&part_path, body).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&part_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        #[cfg(windows)]
        open_compute_host::set_private_file_permissions(&part_path).unwrap();
        parts.push(
            store
                .upload_part(
                    &locator,
                    &mpu_key,
                    &upload_id,
                    i32::try_from(index + 1).unwrap(),
                    &crate::R2PartSource {
                        path: part_path,
                        length: body.len() as u64,
                    },
                    None,
                )
                .await
                .unwrap(),
        );
        part_md5s.extend_from_slice(&hash_bytes(body).md5);
    }
    let completed = store
        .complete_multipart_upload(&locator, &mpu_key, &upload_id, &parts, None)
        .await
        .unwrap();
    assert_eq!(
        completed.etag,
        format!("{}-2", hex::encode(Md5::digest(part_md5s)))
    );
    assert_eq!(completed.key, "mpu.bin");
    assert_eq!(completed.version, version);
    assert_eq!(completed.checksums, R2Checksums::default());
    assert!(
        store
            .list_multipart_upload_ids(&locator, &mpu_key)
            .await
            .unwrap()
            .is_empty()
    );
    let abort_id = store
        .create_multipart_upload(
            &locator,
            &mpu_key,
            &uuid::Uuid::now_v7().hyphenated().to_string(),
            &R2MultipartCreateOptions::default(),
        )
        .await
        .unwrap();
    store
        .abort_multipart_upload(&locator, &mpu_key, &abort_id)
        .await
        .unwrap();
}
