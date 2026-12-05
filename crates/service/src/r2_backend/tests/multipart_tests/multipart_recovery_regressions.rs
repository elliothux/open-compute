use super::*;
use open_compute_artifacts::{Fault, R2BucketLocator, R2UploadedPart};
use open_compute_storage::r2::R2BucketRecord;
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(2);
const DATA: &[u8] = b"original multipart bytes";

struct Recovery {
    fixture: Fixture,
    bucket: R2BucketRecord,
    locator: R2BucketLocator,
}

impl Recovery {
    async fn new() -> Self {
        let fixture = fixture().await;
        let bucket = R2BucketRepository::new(fixture.storage.db())
            .get(fixture.storage.identity().instance_id, fixture.resource)
            .unwrap();
        let locator = fixture
            .objects
            .locator(fixture.resource, &bucket.physical_prefix)
            .unwrap();
        Self {
            fixture,
            bucket,
            locator,
        }
    }

    fn uploads(&self) -> R2MultipartRepository<'_> {
        R2MultipartRepository::new(self.fixture.storage.db())
    }

    fn objects(&self) -> R2ObjectRepository<'_> {
        R2ObjectRepository::new(self.fixture.storage.db())
    }

    fn upload(&self, id: &str) -> R2MultipartUploadRecord {
        self.uploads()
            .get(self.bucket.resource.instance_id, self.fixture.resource, id)
            .unwrap()
            .unwrap()
    }

    async fn call(&self, operation: &str, payload: Value) -> Response {
        self.fixture
            .service
            .handle(request(
                &self.fixture,
                operation,
                JSON_CONTENT_TYPE,
                Body::from(payload.to_string()),
            ))
            .await
    }

    async fn open(&self, key: &str) -> R2MultipartUploadRecord {
        let response = self
            .call("createMultipartUpload", json!({"key": key, "options": {}}))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let response = body_json(response).await;
        self.upload(response["uploadId"].as_str().unwrap())
    }

    async fn part(&self, upload: &R2MultipartUploadRecord, ssec: Option<&str>) -> Response {
        self.fixture
            .service
            .handle(request(
                &self.fixture,
                "uploadPart",
                FRAME_CONTENT_TYPE,
                part_frame(&upload.object_key, &upload.upload_id, 1, DATA, ssec),
            ))
            .await
    }

    async fn loaded_upload(&self, key: &str) -> (R2MultipartUploadRecord, Vec<R2UploadedPart>) {
        let upload = self.open(key).await;
        let response = self.part(&upload, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let parts = vec![serde_json::from_value(body_json(response).await).unwrap()];
        (upload, parts)
    }

    fn claim_complete(
        &self,
        upload: &R2MultipartUploadRecord,
        parts: &[R2UploadedPart],
    ) -> R2MultipartUploadRecord {
        self.objects()
            .begin_put(
                &R2ObjectRecord {
                    resource_id: upload.resource_id,
                    instance_id: upload.instance_id,
                    object_key: upload.object_key.clone(),
                    object_version: upload.object_version.clone(),
                    ssec_key_md5: None,
                    ssec_envelope: None,
                },
                100,
            )
            .unwrap();
        self.uploads()
            .begin_complete(
                upload.instance_id,
                upload.resource_id,
                &upload.upload_id,
                &upload.object_key,
                &serde_json::to_string(parts).unwrap(),
                101,
            )
            .unwrap()
    }

    async fn reconcile(&self, drain_all: bool) -> Result<u64, PlatformError> {
        multipart::reconcile_bucket_multipart(
            &self.fixture.storage,
            &self.fixture.objects,
            &self.bucket,
            false,
            drain_all,
            TIMEOUT,
        )
        .await
    }

    async fn complete(
        &self,
        upload: &R2MultipartUploadRecord,
        parts: &[R2UploadedPart],
    ) -> Response {
        self.call(
            "completeMultipartUpload",
            json!({
                "key": upload.object_key, "uploadId": upload.upload_id, "parts": parts
            }),
        )
        .await
    }

    fn assert_committed(&self, upload: &R2MultipartUploadRecord, response: &Value) {
        let current = self.upload(&upload.upload_id);
        assert_eq!(current.state, R2MultipartState::Completed);
        assert_eq!(current.provider_upload_id, upload.provider_upload_id);
        assert_eq!(current.object_version, upload.object_version);
        let record = self
            .objects()
            .get(upload.instance_id, upload.resource_id, &upload.object_key)
            .unwrap()
            .unwrap();
        assert_eq!(record.object_version, upload.object_version);
        assert_eq!(response["version"], upload.object_version);
        assert_eq!(response["size"], DATA.len());
        assert!(
            self.objects()
                .get_mutation(upload.instance_id, upload.resource_id, &upload.object_key)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            serde_json::from_str::<Value>(current.completed_metadata.as_deref().unwrap()).unwrap(),
            *response
        );
    }
}

#[tokio::test]
async fn catalog_completion_retries_and_recovers_after_lost_provider_response_or_receipt() {
    let recovery = Recovery::new().await;
    let mock = &recovery.fixture.mock;

    let (upload, parts) = recovery.loaded_upload("late-complete").await;
    let completing = recovery.claim_complete(&upload, &parts);
    mock.set_fault(Fault::CompleteResponseLoss);
    assert_eq!(recovery.reconcile(false).await.unwrap(), 1);
    mock.set_fault(Fault::None);
    let replay = recovery.complete(&upload, &parts).await;
    assert_eq!(replay.status(), StatusCode::OK);
    recovery.assert_committed(&upload, &body_json(replay).await);
    assert_eq!(
        recovery.upload(&upload.upload_id).completion_manifest,
        completing.completion_manifest
    );

    let (upload, parts) = recovery.loaded_upload("receipt-write").await;
    let completing = recovery.claim_complete(&upload, &parts);
    let db =
        rusqlite::Connection::open(recovery.fixture.storage.data_dir().control_db_path()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER test_receipt_failure BEFORE UPDATE OF state ON r2_multipart_uploads
         WHEN NEW.state='completed' BEGIN SELECT RAISE(ABORT, 'test receipt failure'); END;",
    )
    .unwrap();
    assert!(recovery.reconcile(false).await.is_err());
    assert_eq!(recovery.upload(&upload.upload_id), completing);
    assert_eq!(mock.multipart_upload_count(), 0);
    let committed = recovery
        .objects()
        .get(upload.instance_id, upload.resource_id, &upload.object_key)
        .unwrap()
        .unwrap();
    assert_eq!(committed.object_version, upload.object_version);
    assert!(
        recovery
            .objects()
            .get_mutation(upload.instance_id, upload.resource_id, &upload.object_key)
            .unwrap()
            .is_none()
    );

    db.execute_batch("DROP TRIGGER test_receipt_failure")
        .unwrap();
    mock.clear_recorded();
    assert_eq!(recovery.reconcile(false).await.unwrap(), 1);
    assert!(
        mock.recorded()
            .iter()
            .all(|request| request.method == "HEAD")
    );
    let replay = recovery.complete(&upload, &parts).await;
    assert_eq!(replay.status(), StatusCode::OK);
    recovery.assert_committed(&upload, &body_json(replay).await);
    assert_eq!(recovery.reconcile(false).await.unwrap(), 0);
}

#[tokio::test]
async fn known_completion_failure_preserves_parts_until_owned_retry() {
    let recovery = Recovery::new().await;
    let (upload, parts) = recovery.loaded_upload("known-failure").await;
    let id = &upload.upload_id;
    let key = &upload.object_key;
    let stored = recovery.uploads().list_parts(id).unwrap();
    let completing = recovery.claim_complete(&upload, &parts);

    let mock = &recovery.fixture.mock;
    mock.set_fault(Fault::NotFound);
    assert_eq!(recovery.reconcile(false).await.unwrap(), 1);
    assert_eq!(recovery.upload(id), upload);
    assert_eq!(recovery.uploads().list_parts(id).unwrap(), stored);
    assert_eq!(mock.multipart_upload_count(), 1);
    let mutation = recovery
        .objects()
        .get_mutation(upload.instance_id, upload.resource_id, key)
        .unwrap()
        .unwrap();
    assert_eq!(
        mutation.pending_version.as_deref(),
        Some(upload.object_version.as_str())
    );
    assert!(
        recovery
            .objects()
            .get(upload.instance_id, upload.resource_id, key)
            .unwrap()
            .is_none()
    );

    recovery
        .uploads()
        .begin_complete(
            upload.instance_id,
            upload.resource_id,
            id,
            key,
            completing.completion_manifest.as_deref().unwrap(),
            102,
        )
        .unwrap();
    let retry = recovery.complete(&upload, &parts).await;
    assert_eq!(
        retry.headers()[ERROR_HEADER],
        ErrorCode::R2MultipartInvalid.as_str()
    );
    assert_eq!(recovery.upload(id), upload);
    assert_eq!(
        recovery
            .objects()
            .get_mutation(upload.instance_id, upload.resource_id, key)
            .unwrap(),
        Some(mutation)
    );

    mock.set_fault(Fault::None);
    assert_eq!(
        objects::reconcile_bucket_objects(
            &recovery.fixture.storage,
            &recovery.fixture.objects,
            &recovery.bucket,
            TIMEOUT,
        )
        .await
        .unwrap(),
        1
    );
    let retry = recovery.complete(&upload, &parts).await;
    assert_eq!(retry.status(), StatusCode::OK);
    recovery.assert_committed(&upload, &body_json(retry).await);
    assert_eq!(recovery.uploads().list_parts(id).unwrap(), stored);
}

#[tokio::test]
async fn abort_response_loss_keeps_exact_provider_id_until_reconciliation() {
    let recovery = Recovery::new().await;
    let upload = recovery.open("same-key").await;
    let peer = recovery.open("same-key").await;
    let abort = json!({"key": upload.object_key, "uploadId": upload.upload_id});
    let mock = &recovery.fixture.mock;
    mock.set_fault(Fault::AbortResponseLoss);
    let response = recovery.call("abortMultipartUpload", abort.clone()).await;
    assert_eq!(
        response.headers()[ERROR_HEADER],
        ErrorCode::R2ResultUnknown.as_str()
    );
    let mut aborting = upload.clone();
    aborting.state = R2MultipartState::Aborting;
    assert_eq!(recovery.upload(&upload.upload_id), aborting);
    assert_eq!(recovery.upload(&peer.upload_id), peer);
    assert_eq!(mock.multipart_upload_count(), 1);

    let error = recovery.reconcile(false).await.unwrap_err();
    assert_eq!(error.code(), ErrorCode::R2ResultUnknown);
    assert_eq!(recovery.upload(&upload.upload_id), aborting);
    assert_eq!(recovery.upload(&peer.upload_id), peer);
    let retry = recovery.call("abortMultipartUpload", abort.clone()).await;
    assert_eq!(
        retry.headers()[ERROR_HEADER],
        ErrorCode::R2ResultUnknown.as_str()
    );
    assert_eq!(recovery.upload(&upload.upload_id), aborting);

    mock.set_fault(Fault::None);
    assert_eq!(recovery.reconcile(false).await.unwrap(), 1);
    let mut aborted = aborting;
    aborted.state = R2MultipartState::Aborted;
    assert_eq!(recovery.upload(&upload.upload_id), aborted);
    assert_eq!(recovery.upload(&peer.upload_id), peer);
    let key = UserObjectKey::parse(&upload.object_key).unwrap();
    assert_eq!(
        recovery
            .fixture
            .objects
            .list_multipart_upload_ids(&recovery.locator, &key)
            .await
            .unwrap(),
        [peer.provider_upload_id.clone().unwrap()]
    );
    mock.clear_recorded();
    assert_eq!(
        recovery.call("abortMultipartUpload", abort).await.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(recovery.reconcile(false).await.unwrap(), 0);
    assert!(mock.recorded().is_empty());
    assert_eq!(recovery.reconcile(true).await.unwrap(), 1);
    assert_eq!(
        recovery.upload(&peer.upload_id).state,
        R2MultipartState::Aborted
    );
    assert_eq!(mock.multipart_upload_count(), 0);
}

#[tokio::test]
async fn completion_rejects_mismatched_parts_and_provider_size_before_publishing() {
    let recovery = Recovery::new().await;
    let (upload, parts) = recovery.loaded_upload("size-mismatch").await;
    let completing = recovery.claim_complete(&upload, &parts);
    let key = UserObjectKey::parse(&upload.object_key).unwrap();
    let mutation = recovery
        .objects()
        .get_mutation(upload.instance_id, upload.resource_id, key.as_str())
        .unwrap()
        .unwrap();
    let mock = &recovery.fixture.mock;
    mock.clear_recorded();
    let wrong_manifest = [R2UploadedPart {
        part_number: 1,
        etag: "different-etag".to_owned(),
    }];
    let response = recovery.complete(&upload, &wrong_manifest).await;
    assert_eq!(
        response.headers()[ERROR_HEADER],
        ErrorCode::R2MultipartInvalid.as_str()
    );
    for (operation, payload) in [
        (
            "abortMultipartUpload",
            json!({"key": "wrong-key", "uploadId": upload.upload_id}),
        ),
        (
            "abortMultipartUpload",
            json!({"key": key.as_str(), "uploadId": upload.upload_id}),
        ),
        (
            "completeMultipartUpload",
            json!({"key": "wrong-key", "uploadId": upload.upload_id, "parts": parts}),
        ),
    ] {
        let rejected = recovery.call(operation, payload).await;
        assert_eq!(
            rejected.headers()[ERROR_HEADER],
            ErrorCode::R2MultipartInvalid.as_str()
        );
    }
    assert!(mock.recorded().is_empty());

    let metadata = recovery
        .fixture
        .objects
        .complete_multipart_upload(
            &recovery.locator,
            &key,
            upload.provider_upload_id.as_deref().unwrap(),
            &parts,
            None,
        )
        .await
        .unwrap();
    let db =
        rusqlite::Connection::open(recovery.fixture.storage.data_dir().control_db_path()).unwrap();
    let set_catalog_size = |size| {
        assert_eq!(
            db.execute(
                "UPDATE r2_multipart_parts SET size=?1 WHERE upload_id=?2 AND part_number=1",
                rusqlite::params![size, upload.upload_id],
            )
            .unwrap(),
            1
        );
    };
    set_catalog_size(metadata.size + 1);
    let error = recovery.reconcile(false).await.unwrap_err();
    assert_eq!(error.code(), ErrorCode::R2ObjectMetadataInvalid);
    let rejected = recovery.complete(&upload, &parts).await;
    assert_eq!(
        rejected.headers()[ERROR_HEADER],
        ErrorCode::R2ObjectMetadataInvalid.as_str()
    );
    assert_eq!(recovery.upload(&upload.upload_id), completing);
    assert_eq!(
        recovery
            .objects()
            .get_mutation(upload.instance_id, upload.resource_id, key.as_str())
            .unwrap(),
        Some(mutation)
    );
    assert!(
        recovery
            .objects()
            .get(upload.instance_id, upload.resource_id, key.as_str())
            .unwrap()
            .is_none()
    );

    set_catalog_size(metadata.size);
    let response = recovery.complete(&upload, &parts).await;
    assert_eq!(response.status(), StatusCode::OK);
    recovery.assert_committed(&upload, &body_json(response).await);
    assert_eq!(recovery.reconcile(false).await.unwrap(), 0);
}

#[tokio::test]
async fn completion_catalog_claim_failure_releases_intent_without_touching_provider() {
    let recovery = Recovery::new().await;
    let (upload, parts) = recovery.loaded_upload("claim-failure").await;
    let db =
        rusqlite::Connection::open(recovery.fixture.storage.data_dir().control_db_path()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER test_claim_failure BEFORE UPDATE OF state ON r2_multipart_uploads
         WHEN NEW.state='completing' BEGIN SELECT RAISE(ABORT, 'test claim failure'); END;",
    )
    .unwrap();
    let mock = &recovery.fixture.mock;
    mock.clear_recorded();
    assert!(
        !recovery
            .complete(&upload, &parts)
            .await
            .status()
            .is_success()
    );
    assert!(mock.recorded().is_empty());
    assert_eq!(recovery.upload(&upload.upload_id), upload);
    assert_eq!(mock.multipart_upload_count(), 1);
    assert!(
        recovery
            .objects()
            .get_mutation(upload.instance_id, upload.resource_id, &upload.object_key)
            .unwrap()
            .is_none()
    );

    db.execute_batch("DROP TRIGGER test_claim_failure").unwrap();
    let response = recovery.complete(&upload, &parts).await;
    assert_eq!(response.status(), StatusCode::OK);
    recovery.assert_committed(&upload, &body_json(response).await);
}

#[tokio::test]
async fn completed_multipart_truncated_stream_releases_pin_and_preserves_authority() {
    let recovery = Recovery::new().await;
    let (upload, parts) = recovery.loaded_upload("truncated-get").await;
    let response = recovery.complete(&upload, &parts).await;
    assert_eq!(response.status(), StatusCode::OK);
    let receipt = body_json(response).await;
    let key = UserObjectKey::parse(&upload.object_key).unwrap();
    let fixture = &recovery.fixture;
    let mock = &fixture.mock;
    mock.set_fault(Fault::MidstreamReset);

    let get = fixture
        .service
        .handle(request(
            fixture,
            "get",
            FRAME_CONTENT_TYPE,
            Body::from(json!({"key": key.as_str(), "options": {}}).to_string()),
        ))
        .await;
    assert_eq!(get.status(), StatusCode::OK, "{:?}", get.headers());
    let mut body = get.into_body().into_data_stream();
    let prefix = body.next().await.unwrap().unwrap();
    let size = u32::from_be_bytes(prefix[..4].try_into().unwrap()) as usize;
    let header: Value = serde_json::from_slice(&prefix[4..4 + size]).unwrap();
    assert_eq!(header["meta"]["version"], upload.object_version);
    assert_eq!(header["meta"]["size"], DATA.len());
    assert_eq!(fixture.pins.count(upload.resource_id), 1);
    let mut received = 0;
    loop {
        match body
            .next()
            .await
            .expect("truncated stream must report an error")
        {
            Ok(chunk) => received += chunk.len(),
            Err(error) => {
                assert!(
                    error
                        .to_string()
                        .contains(ErrorCode::R2ProviderUnavailable.as_str())
                );
                break;
            }
        }
    }
    assert!(received < DATA.len());
    assert!(body.next().await.is_none());
    assert_eq!(fixture.pins.count(upload.resource_id), 0);
    let error = fixture
        .service
        .management_object_get(upload.instance_id, upload.resource_id, &key)
        .await
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::BindingProtocolError);
    assert_eq!(fixture.pins.count(upload.resource_id), 0);

    mock.set_fault(Fault::None);
    let R2GetResult::Body(download) = fixture
        .objects
        .get(&recovery.locator, &key, None, None, None)
        .await
        .unwrap()
    else {
        panic!("expected completed object body")
    };
    let error = read_object_bytes(download.body, download.metadata.size + 1, TIMEOUT)
        .await
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::R2ObjectMetadataInvalid);

    let (metadata, bytes) = fixture
        .service
        .management_object_get(upload.instance_id, upload.resource_id, &key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bytes, DATA);
    assert_eq!(serde_json::to_value(metadata).unwrap(), receipt);
    recovery.assert_committed(&upload, &receipt);
}

#[tokio::test]
async fn failed_create_catalog_writes_reconcile_cleanup_abort_without_touching_owned_upload() {
    let recovery = Recovery::new().await;
    let peer = recovery.open("same-key").await;
    let fixture = &recovery.fixture;
    let mock = &fixture.mock;
    let db = rusqlite::Connection::open(fixture.storage.data_dir().control_db_path()).unwrap();
    let key = UserObjectKey::parse(&peer.object_key).unwrap();
    for (trigger, fault, pending_state) in [
        (
            "BEFORE UPDATE OF provider_upload_id ON r2_multipart_uploads WHEN OLD.state='initiating'",
            Fault::None,
            None,
        ),
        (
            "BEFORE UPDATE OF provider_upload_id ON r2_multipart_uploads WHEN OLD.state='initiating'",
            Fault::AbortResponseLoss,
            Some(R2MultipartState::CreateUnknown),
        ),
        (
            "BEFORE UPDATE OF state ON r2_multipart_uploads WHEN NEW.state='open'",
            Fault::AbortResponseLoss,
            Some(R2MultipartState::Aborting),
        ),
    ] {
        db.execute_batch(&format!(
            "CREATE TRIGGER test_create_failure {trigger}
             BEGIN SELECT RAISE(ABORT, 'test create failure'); END;"
        ))
        .unwrap();
        mock.set_fault(fault);
        let response = recovery
            .call(
                "createMultipartUpload",
                json!({"key": key.as_str(), "options": {}}),
            )
            .await;
        assert!(!response.status().is_success());
        let rows = recovery
            .uploads()
            .list_for_resource(peer.instance_id, peer.resource_id)
            .unwrap();
        let pending = rows
            .iter()
            .find(|row| row.upload_id != peer.upload_id && row.state != R2MultipartState::Aborted);
        assert_eq!(pending.map(|row| row.state), pending_state);
        if let Some(row) = pending {
            assert_eq!(row.object_key, peer.object_key);
            assert_ne!(row.provider_upload_id, peer.provider_upload_id);
            assert_eq!(
                row.provider_upload_id.is_some(),
                row.state == R2MultipartState::Aborting
            );
        }
        assert_eq!(recovery.upload(&peer.upload_id), peer);
        assert_eq!(mock.multipart_upload_count(), 1);

        db.execute_batch("DROP TRIGGER test_create_failure")
            .unwrap();
        mock.set_fault(Fault::None);
        assert_eq!(
            recovery.reconcile(false).await.unwrap(),
            u64::from(pending.is_some())
        );
        assert_eq!(recovery.reconcile(false).await.unwrap(), 0);
        assert_eq!(
            recovery
                .fixture
                .objects
                .list_multipart_upload_ids(&recovery.locator, &key)
                .await
                .unwrap(),
            [peer.provider_upload_id.clone().unwrap()]
        );
        assert_eq!(recovery.upload(&peer.upload_id), peer);
    }

    let retried = recovery.open(key.as_str()).await;
    assert_ne!(retried.upload_id, peer.upload_id);
    assert_ne!(retried.provider_upload_id, peer.provider_upload_id);
    assert_eq!(mock.multipart_upload_count(), 2);
}
