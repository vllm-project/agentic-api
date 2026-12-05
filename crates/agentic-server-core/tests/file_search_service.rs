use agentic_core::storage::create_pool_with_schema;
use agentic_core::storage::file_search::FileSearchStorage;
use agentic_core::tool::file_search::{FileBlobStore, FileSearchService};
use agentic_core::types::file_search::*;
#[cfg(feature = "file-search-pdf")]
use std::fmt::Write as _;
use std::sync::Arc;

#[derive(Default)]
struct MemoryBlobs(std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>);

impl FileBlobStore for MemoryBlobs {
    fn publish<'a>(
        &'a self,
        id: &'a str,
        bytes: &'a [u8],
        _cancelled: &'a tokio_util::sync::CancellationToken,
    ) -> futures::future::BoxFuture<'a, Result<(), FileSearchError>> {
        Box::pin(async move {
            let mut blobs = self.0.lock().unwrap();
            if blobs.contains_key(id) {
                return Err(FileSearchError::Conflict("Blob already exists".into()));
            }
            blobs.insert(id.to_owned(), bytes.to_vec());
            Ok(())
        })
    }

    fn read<'a>(
        &'a self,
        id: &'a str,
        expected_bytes: i64,
        max_bytes: usize,
    ) -> futures::future::BoxFuture<'a, Result<Vec<u8>, FileSearchError>> {
        Box::pin(async move {
            let bytes = self
                .0
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .ok_or_else(|| FileSearchError::Unavailable("Blob is missing".into()))?;
            if bytes.len() > max_bytes || i64::try_from(bytes.len()).ok() != Some(expected_bytes) {
                return Err(FileSearchError::Unavailable("Blob size is invalid".into()));
            }
            Ok(bytes)
        })
    }

    fn remove<'a>(&'a self, id: &'a str) -> futures::future::BoxFuture<'a, Result<(), FileSearchError>> {
        Box::pin(async move {
            self.0.lock().unwrap().remove(id);
            Ok(())
        })
    }
}

struct FailOnceBlobs {
    blobs: MemoryBlobs,
    fail_remove: std::sync::atomic::AtomicBool,
}

impl Default for FailOnceBlobs {
    fn default() -> Self {
        Self {
            blobs: MemoryBlobs::default(),
            fail_remove: std::sync::atomic::AtomicBool::new(true),
        }
    }
}

impl FileBlobStore for FailOnceBlobs {
    fn publish<'a>(
        &'a self,
        id: &'a str,
        bytes: &'a [u8],
        cancelled: &'a tokio_util::sync::CancellationToken,
    ) -> futures::future::BoxFuture<'a, Result<(), FileSearchError>> {
        self.blobs.publish(id, bytes, cancelled)
    }

    fn read<'a>(
        &'a self,
        id: &'a str,
        expected_bytes: i64,
        max_bytes: usize,
    ) -> futures::future::BoxFuture<'a, Result<Vec<u8>, FileSearchError>> {
        self.blobs.read(id, expected_bytes, max_bytes)
    }

    fn remove<'a>(&'a self, id: &'a str) -> futures::future::BoxFuture<'a, Result<(), FileSearchError>> {
        Box::pin(async move {
            if self.fail_remove.swap(false, std::sync::atomic::Ordering::SeqCst) {
                return Err(FileSearchError::Unavailable("injected blob removal failure".into()));
            }
            self.blobs.remove(id).await
        })
    }
}

#[derive(Default)]
struct PausedBlobs {
    blobs: MemoryBlobs,
    published: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

#[derive(Default)]
struct DelayedStageBlobs {
    started: tokio::sync::Notify,
    cancel_seen: std::sync::atomic::AtomicBool,
    staged: std::sync::Mutex<std::collections::HashSet<String>>,
}

#[derive(Default)]
struct LateWriteBlobs {
    blobs: MemoryBlobs,
    started: tokio::sync::Notify,
    resume: tokio::sync::Notify,
    fail_visible_remove: std::sync::atomic::AtomicBool,
}

impl FileBlobStore for LateWriteBlobs {
    fn publish<'a>(
        &'a self,
        id: &'a str,
        bytes: &'a [u8],
        cancelled: &'a tokio_util::sync::CancellationToken,
    ) -> futures::future::BoxFuture<'a, Result<(), FileSearchError>> {
        Box::pin(async move {
            self.started.notify_one();
            self.resume.notified().await;
            self.blobs.publish(id, bytes, cancelled).await
        })
    }

    fn read<'a>(
        &'a self,
        id: &'a str,
        expected_bytes: i64,
        max_bytes: usize,
    ) -> futures::future::BoxFuture<'a, Result<Vec<u8>, FileSearchError>> {
        self.blobs.read(id, expected_bytes, max_bytes)
    }

    fn remove<'a>(&'a self, id: &'a str) -> futures::future::BoxFuture<'a, Result<(), FileSearchError>> {
        Box::pin(async move {
            if self.blobs.0.lock().unwrap().contains_key(id)
                && self
                    .fail_visible_remove
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(FileSearchError::Unavailable("injected late rollback failure".into()));
            }
            self.blobs.remove(id).await
        })
    }
}

impl FileBlobStore for DelayedStageBlobs {
    fn publish<'a>(
        &'a self,
        id: &'a str,
        _bytes: &'a [u8],
        cancelled: &'a tokio_util::sync::CancellationToken,
    ) -> futures::future::BoxFuture<'a, Result<(), FileSearchError>> {
        Box::pin(async move {
            self.started.notify_one();
            // The staging open completes only after cancellation is signalled.
            cancelled.cancelled().await;
            self.cancel_seen.store(true, std::sync::atomic::Ordering::SeqCst);
            self.staged.lock().unwrap().insert(id.to_owned());
            Err(FileSearchError::Unavailable("injected cancelled publication".into()))
        })
    }

    fn read<'a>(
        &'a self,
        _id: &'a str,
        _expected_bytes: i64,
        _max_bytes: usize,
    ) -> futures::future::BoxFuture<'a, Result<Vec<u8>, FileSearchError>> {
        Box::pin(async { Err(FileSearchError::Unavailable("no published blob".into())) })
    }

    fn remove<'a>(&'a self, id: &'a str) -> futures::future::BoxFuture<'a, Result<(), FileSearchError>> {
        Box::pin(async move {
            self.staged.lock().unwrap().remove(id);
            Ok(())
        })
    }
}

impl FileBlobStore for PausedBlobs {
    fn publish<'a>(
        &'a self,
        id: &'a str,
        bytes: &'a [u8],
        cancelled: &'a tokio_util::sync::CancellationToken,
    ) -> futures::future::BoxFuture<'a, Result<(), FileSearchError>> {
        Box::pin(async move {
            self.blobs.publish(id, bytes, cancelled).await?;
            self.published.notify_one();
            self.resume.notified().await;
            Ok(())
        })
    }

    fn read<'a>(
        &'a self,
        id: &'a str,
        expected_bytes: i64,
        max_bytes: usize,
    ) -> futures::future::BoxFuture<'a, Result<Vec<u8>, FileSearchError>> {
        self.blobs.read(id, expected_bytes, max_bytes)
    }

    fn remove<'a>(&'a self, id: &'a str) -> futures::future::BoxFuture<'a, Result<(), FileSearchError>> {
        self.blobs.remove(id)
    }
}

#[tokio::test]
async fn vision_upload_is_readable_through_the_files_api() {
    let service = service().await;
    let file = service
        .upload_file("plot.png", "image/png; charset=binary", "vision", b"png".to_vec())
        .await
        .unwrap();
    assert_eq!(file.filename, "plot.png");
    assert_eq!(file.purpose, "vision");
    assert_eq!(service.file_content(&file.id).await.unwrap(), b"png");
    assert_eq!(
        service
            .file_content("file-01a15d85-a1db-76f3-918e-b31d6819a316")
            .await
            .unwrap_err()
            .status_code(),
        404
    );
}

#[tokio::test]
async fn unknown_upload_purpose_is_rejected() {
    let service = service().await;
    let error = service
        .upload_file("notes.txt", "text/plain", "bogus", b"text".to_vec())
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), 400);
    assert_eq!(
        error.public_message(),
        "'bogus' is not one of ['fine-tune', 'assistants', 'batch', 'user_data', 'vision', 'evals'] - 'purpose'"
    );
}

#[tokio::test]
async fn vision_upload_rejects_non_image_content_and_empty_files() {
    let service = service().await;
    let error = service
        .upload_file("notes.txt", "text/plain", "vision", b"text".to_vec())
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), 400);
    assert_eq!(
        error.public_message(),
        "Invalid file format text/plain. Supported formats: \"gif\", \"jpeg\", \"jpg\", \"png\", \"webp\""
    );
    let error = service
        .upload_file("empty.txt", "text/plain", "user_data", Vec::new())
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), 400);
    assert_eq!(error.public_message(), "File is empty.");
}

#[tokio::test]
async fn injected_blob_store_shares_the_sql_search_service() {
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let blobs = Arc::new(MemoryBlobs::default());
    let service = FileSearchService::with_providers(
        Arc::new(FileSearchStorage::new(pool)),
        blobs.clone(),
        Arc::new(reqwest::Client::new()),
        &FileSearchConfig::default(),
    )
    .unwrap();
    let file = service
        .upload_file("notes.txt", "text/plain", "assistants", b"reef notes".to_vec())
        .await
        .unwrap();
    assert_eq!(service.file_content(&file.id).await.unwrap(), b"reef notes");
    let store = service
        .create_vector_store(CreateVectorStoreRequest {
            file_ids: vec![file.id.clone()],
            ..CreateVectorStoreRequest::default()
        })
        .await
        .unwrap();
    let found = service.search(&[store.id], &query("reef")).await.unwrap();
    assert_eq!(found.data.len(), 1);
    assert_eq!(found.data[0].file_id, file.id);
    service.delete_file(&file.id).await.unwrap();
    assert!(blobs.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_blob_removal_can_be_retried_after_metadata_deletion_and_service_restart() {
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let blobs = Arc::new(FailOnceBlobs::default());
    let service = FileSearchService::with_providers(
        Arc::new(FileSearchStorage::new(pool.clone())),
        blobs.clone(),
        Arc::new(reqwest::Client::new()),
        &FileSearchConfig::default(),
    )
    .unwrap();
    let file = service
        .upload_file("retry.txt", "text/plain", "assistants", b"keep until removed".to_vec())
        .await
        .unwrap();
    assert_eq!(service.delete_file(&file.id).await.unwrap_err().status_code(), 503);
    assert_eq!(service.get_file(&file.id).await.unwrap_err().status_code(), 404);
    assert!(blobs.blobs.0.lock().unwrap().contains_key(&file.id));
    let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_search_blob_cleanup WHERE file_id = $1")
        .bind(&file.id)
        .fetch_one(pool.as_ref())
        .await
        .unwrap();
    assert_eq!(pending, 1);
    drop(service);
    let restarted = FileSearchService::with_providers(
        Arc::new(FileSearchStorage::new(pool.clone())),
        blobs.clone(),
        Arc::new(reqwest::Client::new()),
        &FileSearchConfig::default(),
    )
    .unwrap();
    assert!(restarted.delete_file(&file.id).await.unwrap().deleted);
    assert!(!blobs.blobs.0.lock().unwrap().contains_key(&file.id));
    let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_search_blob_cleanup WHERE file_id = $1")
        .bind(&file.id)
        .fetch_one(pool.as_ref())
        .await
        .unwrap();
    assert_eq!(pending, 0);
    assert_eq!(restarted.delete_file(&file.id).await.unwrap_err().status_code(), 404);
}

#[tokio::test]
async fn file_deletion_succeeds_when_cleanup_marker_disappears_after_metadata_deletion() {
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let blobs = Arc::new(MemoryBlobs::default());
    let service = FileSearchService::with_providers(
        Arc::new(FileSearchStorage::new(pool.clone())),
        blobs.clone(),
        Arc::new(reqwest::Client::new()),
        &FileSearchConfig::default(),
    )
    .unwrap();
    let file = service
        .upload_file("race.txt", "text/plain", "assistants", b"cleanup race".to_vec())
        .await
        .unwrap();
    // Emulate the missing marker state left by reconciliation after deletion,
    // without relying on task scheduling.
    sqlx::raw_sql(
        "CREATE TRIGGER clear_cleanup_after_file_delete AFTER DELETE ON file_search_files \
         BEGIN DELETE FROM file_search_blob_cleanup WHERE file_id = OLD.id; END;",
    )
    .execute(pool.as_ref())
    .await
    .unwrap();
    assert!(service.delete_file(&file.id).await.unwrap().deleted);
    assert!(blobs.0.lock().unwrap().is_empty());
    assert_eq!(service.get_file(&file.id).await.unwrap_err().status_code(), 404);
}

#[tokio::test]
async fn rejected_metadata_and_failed_blob_removal_are_reconciled_after_restart() {
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let blobs = Arc::new(FailOnceBlobs::default());
    let service = FileSearchService::with_providers(
        Arc::new(FileSearchStorage::new(pool.clone())),
        blobs.clone(),
        Arc::new(reqwest::Client::new()),
        &FileSearchConfig::default(),
    )
    .unwrap();
    sqlx::raw_sql("CREATE TRIGGER reject_upload BEFORE INSERT ON file_search_files BEGIN SELECT RAISE(ABORT, 'injected upload failure'); END;")
        .execute(pool.as_ref())
        .await
        .unwrap();
    assert_eq!(
        service
            .upload_file("orphan.txt", "text/plain", "assistants", b"orphan".to_vec())
            .await
            .unwrap_err()
            .status_code(),
        503
    );
    let orphan_id = blobs.blobs.0.lock().unwrap().keys().next().unwrap().clone();
    let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_search_blob_cleanup WHERE file_id = $1")
        .bind(&orphan_id)
        .fetch_one(pool.as_ref())
        .await
        .unwrap();
    assert_eq!(pending, 1);
    // The dead publisher's lease has elapsed before recovery claims it.
    sqlx::query("UPDATE file_search_blob_cleanup SET lease_expires_at = 0 WHERE file_id = $1")
        .bind(&orphan_id)
        .execute(pool.as_ref())
        .await
        .unwrap();
    drop(service);
    let restarted = FileSearchService::with_providers(
        Arc::new(FileSearchStorage::new(pool.clone())),
        blobs.clone(),
        Arc::new(reqwest::Client::new()),
        &FileSearchConfig::default(),
    )
    .unwrap();
    restarted.reconcile_blob_cleanup().await.unwrap();
    assert!(blobs.blobs.0.lock().unwrap().is_empty());
    let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_search_blob_cleanup WHERE file_id = $1")
        .bind(&orphan_id)
        .fetch_one(pool.as_ref())
        .await
        .unwrap();
    assert_eq!(pending, 1);
}

#[tokio::test]
async fn recovery_skips_live_uploads_and_fences_expired_owners() {
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let blobs = Arc::new(PausedBlobs::default());
    let service = FileSearchService::with_providers(
        Arc::new(FileSearchStorage::new(pool.clone())),
        blobs.clone(),
        Arc::new(reqwest::Client::new()),
        &FileSearchConfig::default(),
    )
    .unwrap();
    let recovery = service.clone();
    let uploading = service.clone();
    let first = tokio::spawn(async move {
        uploading
            .upload_file("live.txt", "text/plain", "assistants", b"live".to_vec())
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(3), blobs.published.notified())
        .await
        .unwrap();
    recovery.reconcile_blob_cleanup().await.unwrap();
    assert_eq!(blobs.blobs.0.lock().unwrap().len(), 1);
    blobs.resume.notify_one();
    let live = first.await.unwrap().unwrap();
    assert_eq!(service.file_content(&live.id).await.unwrap(), b"live");

    let uploading = service.clone();
    let second = tokio::spawn(async move {
        uploading
            .upload_file("expired.txt", "text/plain", "assistants", b"expired".to_vec())
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(3), blobs.published.notified())
        .await
        .unwrap();
    let expired_id = blobs
        .blobs
        .0
        .lock()
        .unwrap()
        .keys()
        .find(|id| *id != &live.id)
        .unwrap()
        .clone();
    sqlx::query("UPDATE file_search_blob_cleanup SET lease_expires_at = 0 WHERE file_id = $1")
        .bind(&expired_id)
        .execute(pool.as_ref())
        .await
        .unwrap();
    recovery.reconcile_blob_cleanup().await.unwrap();
    blobs.resume.notify_one();
    assert_eq!(second.await.unwrap().unwrap_err().status_code(), 503);
    assert_eq!(service.get_file(&expired_id).await.unwrap_err().status_code(), 404);
    assert!(!blobs.blobs.0.lock().unwrap().contains_key(&expired_id));
    assert_eq!(service.file_content(&live.id).await.unwrap(), b"live");
}

#[tokio::test]
async fn recovery_retains_intent_for_late_write_and_failed_rollback() {
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let blobs = Arc::new(LateWriteBlobs {
        fail_visible_remove: std::sync::atomic::AtomicBool::new(true),
        ..LateWriteBlobs::default()
    });
    let service = FileSearchService::with_providers(
        Arc::new(FileSearchStorage::new(pool.clone())),
        blobs.clone(),
        Arc::new(reqwest::Client::new()),
        &FileSearchConfig::default(),
    )
    .unwrap();
    let uploading = service.clone();
    let upload = tokio::spawn(async move {
        uploading
            .upload_file("late.txt", "text/plain", "assistants", b"late bytes".to_vec())
            .await
    });
    blobs.started.notified().await;
    let id: String = sqlx::query_scalar("SELECT file_id FROM file_search_blob_cleanup")
        .fetch_one(pool.as_ref())
        .await
        .unwrap();
    sqlx::query("UPDATE file_search_blob_cleanup SET lease_expires_at = 0 WHERE file_id = $1")
        .bind(&id)
        .execute(pool.as_ref())
        .await
        .unwrap();
    service.reconcile_blob_cleanup().await.unwrap();
    assert!(blobs.blobs.0.lock().unwrap().is_empty());
    blobs.resume.notify_one();
    assert_eq!(upload.await.unwrap().unwrap_err().status_code(), 503);
    assert!(blobs.blobs.0.lock().unwrap().contains_key(&id));
    let intent: String = sqlx::query_scalar("SELECT intent FROM file_search_blob_cleanup WHERE file_id = $1")
        .bind(&id)
        .fetch_one(pool.as_ref())
        .await
        .unwrap();
    assert_eq!(intent, "abandoned");
    sqlx::query("UPDATE file_search_blob_cleanup SET lease_expires_at = 0 WHERE file_id = $1")
        .bind(&id)
        .execute(pool.as_ref())
        .await
        .unwrap();
    service.reconcile_blob_cleanup().await.unwrap();
    assert!(blobs.blobs.0.lock().unwrap().is_empty());
    assert_eq!(service.get_file(&id).await.unwrap_err().status_code(), 404);
}

#[tokio::test]
async fn renewal_failure_drains_staging_before_cleanup() {
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let blobs = Arc::new(DelayedStageBlobs::default());
    let service = FileSearchService::with_providers(
        Arc::new(FileSearchStorage::new(pool.clone())),
        blobs.clone(),
        Arc::new(reqwest::Client::new()),
        &FileSearchConfig::default(),
    )
    .unwrap();
    let upload = tokio::spawn(async move {
        service
            .upload_file("slow.txt", "text/plain", "assistants", b"slow".to_vec())
            .await
    });
    blobs.started.notified().await;
    let id: String = sqlx::query_scalar("SELECT file_id FROM file_search_blob_cleanup")
        .fetch_one(pool.as_ref())
        .await
        .unwrap();
    sqlx::query("UPDATE file_search_blob_cleanup SET owner_token = 'claimed', intent = 'recovery' WHERE file_id = $1")
        .bind(&id)
        .execute(pool.as_ref())
        .await
        .unwrap();
    let failure = tokio::time::timeout(std::time::Duration::from_secs(30), upload)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(failure.status_code(), 503);
    assert!(blobs.cancel_seen.load(std::sync::atomic::Ordering::SeqCst));
    assert!(blobs.staged.lock().unwrap().is_empty());
}

#[tokio::test]
async fn listed_stores_include_current_attachment_counts_and_usage() {
    let service = service().await;
    let file = service
        .upload_file(
            "counts.txt",
            "text/plain",
            "assistants",
            b"count this attachment".to_vec(),
        )
        .await
        .unwrap();
    let populated = service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    let empty = service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    service
        .attach_file(
            &populated.id,
            AttachFileRequest {
                file_id: file.id.clone(),
                ..AttachFileRequest::default()
            },
        )
        .await
        .unwrap();
    let listed = service.list_vector_stores(&ListParams::default()).await.unwrap();
    let populated = listed.data.iter().find(|store| store.id == populated.id).unwrap();
    assert_eq!(populated.file_counts.total, 1);
    assert_eq!(populated.file_counts.completed, 1);
    assert!(populated.usage_bytes > 0);
    let empty = listed.data.iter().find(|store| store.id == empty.id).unwrap();
    assert_eq!(empty.file_counts.total, 0);
    assert_eq!(empty.usage_bytes, 0);
}

struct TestService {
    service: FileSearchService,
    _files: tempfile::TempDir,
}

impl std::ops::Deref for TestService {
    type Target = FileSearchService;
    fn deref(&self) -> &Self::Target {
        &self.service
    }
}

fn file_config(files: &tempfile::TempDir) -> FileSearchConfig {
    FileSearchConfig {
        files_storage_dir: Some(files.path().to_owned()),
        ..FileSearchConfig::default()
    }
}

async fn service() -> TestService {
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let files = tempfile::tempdir().unwrap();
    let service = FileSearchService::new(pool, Arc::new(reqwest::Client::new()), file_config(&files)).unwrap();
    TestService { service, _files: files }
}

fn query(text: &str) -> SearchRequest {
    SearchRequest {
        query: SearchQuery::Text(text.into()),
        ..SearchRequest::default()
    }
}

#[tokio::test]
async fn local_files_store_generated_keys_restart_and_delete() {
    let files = tempfile::tempdir().unwrap();
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let config = file_config(&files);
    let service = FileSearchService::new(pool.clone(), Arc::new(reqwest::Client::new()), config.clone()).unwrap();
    let file = service
        .upload_file("../../outside.txt", "text/plain", "assistants", b"on disk".to_vec())
        .await
        .unwrap();
    assert_eq!(tokio::fs::read(files.path().join(&file.id)).await.unwrap(), b"on disk");
    let encoded: String = sqlx::query_scalar("SELECT content_base64 FROM file_search_files WHERE id = $1")
        .bind(&file.id)
        .fetch_one(pool.as_ref())
        .await
        .unwrap();
    assert!(encoded.is_empty(), "new uploads must not duplicate bytes in SQL");
    assert_eq!(std::fs::read_dir(files.path()).unwrap().count(), 1);
    drop(service);
    let restarted = FileSearchService::new(pool, Arc::new(reqwest::Client::new()), config).unwrap();
    assert_eq!(restarted.file_content(&file.id).await.unwrap(), b"on disk");
    restarted.delete_file(&file.id).await.unwrap();
    assert!(!files.path().join(&file.id).exists());
    assert_eq!(restarted.get_file(&file.id).await.unwrap_err().status_code(), 404);
}

#[tokio::test]
async fn local_files_accept_binary_uploads_but_validate_ingestion() {
    let service = service().await;
    let bytes = vec![0, 255, 128, 1];
    let file = service
        .upload_file("payload.bin", "application/octet-stream", "user_data", bytes.clone())
        .await
        .unwrap();
    assert_eq!(service.file_content(&file.id).await.unwrap(), bytes);
    let store = service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    assert_eq!(
        service
            .attach_file(
                &store.id,
                AttachFileRequest {
                    file_id: file.id,
                    ..AttachFileRequest::default()
                }
            )
            .await
            .unwrap_err()
            .status_code(),
        400
    );
}

#[tokio::test]
async fn local_files_report_malformed_keys_as_missing_and_missing_blobs_as_storage_failures() {
    let files = tempfile::tempdir().unwrap();
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let service = FileSearchService::new(pool, Arc::new(reqwest::Client::new()), file_config(&files)).unwrap();
    for key in [
        "../outside",
        "/tmp/outside",
        "file-../outside",
        "file-invalid",
        "file-00000000-0000-0000-0000-000000000000/child",
    ] {
        assert_eq!(service.file_content(key).await.unwrap_err().status_code(), 404);
        assert_eq!(service.delete_file(key).await.unwrap_err().status_code(), 404);
    }
    let file = service
        .upload_file("lost.txt", "text/plain", "assistants", b"lost".to_vec())
        .await
        .unwrap();
    tokio::fs::remove_file(files.path().join(&file.id)).await.unwrap();
    assert_eq!(service.file_content(&file.id).await.unwrap_err().status_code(), 503);
    assert_eq!(service.get_file(&file.id).await.unwrap().id, file.id);
}

#[tokio::test]
async fn local_files_publication_failure_and_cancellation_clean_up_bytes() {
    let files = tempfile::tempdir().unwrap();
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let service = FileSearchService::new(pool.clone(), Arc::new(reqwest::Client::new()), file_config(&files)).unwrap();
    sqlx::raw_sql("CREATE TRIGGER reject_upload BEFORE INSERT ON file_search_files BEGIN SELECT RAISE(ABORT, 'injected upload failure'); END;").execute(pool.as_ref()).await.unwrap();
    assert!(
        service
            .upload_file("fail.txt", "text/plain", "assistants", b"failure".to_vec())
            .await
            .is_err()
    );
    assert_eq!(std::fs::read_dir(files.path()).unwrap().count(), 0);
    sqlx::raw_sql("DROP TRIGGER reject_upload;")
        .execute(pool.as_ref())
        .await
        .unwrap();
    let connection = pool.acquire().await.unwrap();
    let cloned = service.clone();
    let upload = tokio::spawn(async move {
        cloned
            .upload_file("cancel.txt", "text/plain", "assistants", b"cancelled".to_vec())
            .await
    });
    // Cleanup intent must be committed before bytes are published. Holding
    // the only connection now blocks publication itself.
    tokio::task::yield_now().await;
    upload.abort();
    assert!(upload.await.unwrap_err().is_cancelled());
    drop(connection);
    assert_eq!(std::fs::read_dir(files.path()).unwrap().count(), 0);
    assert!(
        service
            .list_files(&ListParams::default())
            .await
            .unwrap()
            .data
            .is_empty()
    );
}

#[tokio::test]
async fn local_files_preserve_legacy_database_content() {
    use base64::Engine as _;
    let files = tempfile::tempdir().unwrap();
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let service = FileSearchService::new(pool.clone(), Arc::new(reqwest::Client::new()), file_config(&files)).unwrap();
    let file = FileObject {
        id: format!("file-{}", uuid::Uuid::now_v7()),
        object: "file".into(),
        bytes: 11,
        created_at: 0,
        filename: "legacy.txt".into(),
        purpose: "assistants".into(),
        status: "processed".into(),
        expires_at: None,
    };
    sqlx::query("INSERT INTO file_search_files (id, created_at, data, content_type, content_base64) VALUES ($1, 0, $2, 'text/plain', $3)")
        .bind(&file.id).bind(serde_json::to_string(&file).unwrap()).bind(base64::engine::general_purpose::STANDARD.encode(b"legacy reef")).execute(pool.as_ref()).await.unwrap();
    assert_eq!(service.file_content(&file.id).await.unwrap(), b"legacy reef");
    let store = service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    service
        .attach_file(
            &store.id,
            AttachFileRequest {
                file_id: file.id.clone(),
                ..AttachFileRequest::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(service.search(&[store.id], &query("reef")).await.unwrap().data.len(), 1);
    service.delete_file(&file.id).await.unwrap();
    assert_eq!(std::fs::read_dir(files.path()).unwrap().count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn local_files_do_not_follow_blob_symlinks_or_read_oversized_replacements() {
    let files = tempfile::tempdir().unwrap();
    let outside = tempfile::NamedTempFile::new().unwrap();
    tokio::fs::write(outside.path(), b"private outside content")
        .await
        .unwrap();
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let service = FileSearchService::new(pool, Arc::new(reqwest::Client::new()), file_config(&files)).unwrap();
    let file = service
        .upload_file("safe.txt", "text/plain", "assistants", b"safe".to_vec())
        .await
        .unwrap();
    let path = files.path().join(&file.id);
    tokio::fs::remove_file(&path).await.unwrap();
    std::os::unix::fs::symlink(outside.path(), &path).unwrap();
    assert_eq!(service.file_content(&file.id).await.unwrap_err().status_code(), 503);
    tokio::fs::remove_file(&path).await.unwrap();
    let oversized = tokio::fs::File::create(&path).await.unwrap();
    oversized
        .set_len((agentic_core::tool::file_search::MAX_FILE_BYTES + 1) as u64)
        .await
        .unwrap();
    assert_eq!(service.file_content(&file.id).await.unwrap_err().status_code(), 503);
    service.delete_file(&file.id).await.unwrap();
    assert_eq!(
        tokio::fs::read(outside.path()).await.unwrap(),
        b"private outside content"
    );
}

#[tokio::test]
async fn uploads_keep_capacity_reserved_while_waiting_for_database() {
    let files = tempfile::tempdir().unwrap();
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let service = FileSearchService::new(pool.clone(), Arc::new(reqwest::Client::new()), file_config(&files)).unwrap();
    let connection = pool.acquire().await.unwrap();
    let mut uploads =
        Box::pin(futures::future::join_all((0..4).map(|_| {
            service.upload_file("queued.txt", "text/plain", "assistants", b"queued".to_vec())
        })));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut uploads)
            .await
            .is_err()
    );
    let overflow = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        service.upload_file("overflow.txt", "text/plain", "assistants", b"overflow".to_vec()),
    )
    .await;
    drop(connection);
    assert!(uploads.await.into_iter().all(|result| result.is_ok()));
    assert_eq!(
        overflow
            .expect("busy upload must fail without waiting for SQL")
            .unwrap_err()
            .status_code(),
        503
    );
}

#[tokio::test]
async fn before_pagination_returns_adjacent_files_stores_and_attachments() {
    let service = service().await;
    let mut stores = Vec::new();
    let mut files = Vec::new();
    for _ in 0..6 {
        stores.push(
            service
                .create_vector_store(CreateVectorStoreRequest::default())
                .await
                .unwrap()
                .id,
        );
        files.push(
            service
                .upload_file("page.txt", "text/plain", "assistants", b"pagination".to_vec())
                .await
                .unwrap()
                .id,
        );
    }
    for file in &files {
        service
            .attach_file(
                &stores[0],
                AttachFileRequest {
                    file_id: file.clone(),
                    ..AttachFileRequest::default()
                },
            )
            .await
            .unwrap();
    }
    for order in [ListOrder::Asc, ListOrder::Desc] {
        let full = ListParams {
            order: Some(order),
            ..ListParams::default()
        };
        let file_ids: Vec<_> = service
            .list_files(&full)
            .await
            .unwrap()
            .data
            .into_iter()
            .map(|file| file.id)
            .collect();
        let store_ids: Vec<_> = service
            .list_vector_stores(&full)
            .await
            .unwrap()
            .data
            .into_iter()
            .map(|store| store.id)
            .collect();
        let attachment_ids: Vec<_> = service
            .list_vector_store_files(&stores[0], &full)
            .await
            .unwrap()
            .data
            .into_iter()
            .map(|file| file.id)
            .collect();
        let before = |id: &String| ListParams {
            limit: Some(2),
            before: Some(id.clone()),
            order: Some(order),
            after: None,
            purpose: None,
            filter: None,
        };
        let page = service.list_files(&before(&file_ids[5])).await.unwrap();
        assert!(page.has_more);
        assert_eq!(
            page.data.into_iter().map(|file| file.id).collect::<Vec<_>>(),
            file_ids[3..5]
        );
        let page = service.list_vector_stores(&before(&store_ids[5])).await.unwrap();
        assert!(page.has_more);
        assert_eq!(
            page.data.into_iter().map(|store| store.id).collect::<Vec<_>>(),
            store_ids[3..5]
        );
        let page = service
            .list_vector_store_files(&stores[0], &before(&attachment_ids[5]))
            .await
            .unwrap();
        assert!(page.has_more);
        assert_eq!(
            page.data.into_iter().map(|file| file.id).collect::<Vec<_>>(),
            attachment_ids[3..5]
        );
    }
}

#[tokio::test]
async fn listing_files_by_purpose_keeps_keyset_pagination_within_the_filter() {
    let service = service().await;
    let mut vision_ids = Vec::new();
    for index in 0..3 {
        vision_ids.push(
            service
                .upload_file(
                    &format!("chart-{index}.png"),
                    "image/png",
                    "vision",
                    format!("png-{index}").into_bytes(),
                )
                .await
                .unwrap()
                .id,
        );
        service
            .upload_file(
                &format!("notes-{index}.txt"),
                "text/plain",
                "user_data",
                format!("text-{index}").into_bytes(),
            )
            .await
            .unwrap();
    }

    let first = service
        .list_files(&ListParams {
            purpose: Some("vision".into()),
            limit: Some(2),
            order: Some(ListOrder::Asc),
            ..ListParams::default()
        })
        .await
        .unwrap();
    assert!(first.has_more);
    assert_eq!(
        first.data.iter().map(|file| file.id.as_str()).collect::<Vec<_>>(),
        vision_ids[..2]
    );
    assert!(first.data.iter().all(|file| file.purpose == "vision"));

    let second = service
        .list_files(&ListParams {
            purpose: Some("vision".into()),
            limit: Some(2),
            order: Some(ListOrder::Asc),
            after: first.last_id.clone(),
            ..ListParams::default()
        })
        .await
        .unwrap();
    assert!(!second.has_more);
    assert_eq!(
        second.data.iter().map(|file| file.id.as_str()).collect::<Vec<_>>(),
        vision_ids[2..]
    );

    let none = service
        .list_files(&ListParams {
            purpose: Some("evals".into()),
            ..ListParams::default()
        })
        .await
        .unwrap();
    assert!(none.data.is_empty());
}

#[tokio::test]
async fn upload_attach_search_survives_service_recreation_and_deletion() {
    let files = tempfile::tempdir().unwrap();
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let client = Arc::new(reqwest::Client::new());
    let service = FileSearchService::new(pool.clone(), client.clone(), file_config(&files)).unwrap();
    let bytes = b"The conservation policy protects coral reefs and marine ecosystems.".to_vec();
    let file = service
        .upload_file("ocean.txt", "text/plain", "assistants", bytes.clone())
        .await
        .unwrap();
    let store = service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    service
        .attach_file(
            &store.id,
            AttachFileRequest {
                file_id: file.id.clone(),
                ..AttachFileRequest::default()
            },
        )
        .await
        .unwrap();
    drop(service);
    let recreated = FileSearchService::new(pool, client, file_config(&files)).unwrap();
    assert_eq!(recreated.file_content(&file.id).await.unwrap(), bytes);
    let found = recreated
        .search(std::slice::from_ref(&store.id), &query("coral"))
        .await
        .unwrap();
    assert_eq!(found.data.len(), 1);
    assert_eq!(found.data[0].file_id, file.id);
    assert_eq!(found.data[0].filename, "ocean.txt");
    assert!(found.data[0].content[0].text.contains("coral reefs"));
    recreated.delete_file(&file.id).await.unwrap();
    assert_eq!(
        recreated.get_vector_store(&store.id).await.unwrap().file_counts.total,
        0
    );
    assert!(
        recreated
            .search(&[store.id], &query("coral"))
            .await
            .unwrap()
            .data
            .is_empty()
    );
}

#[tokio::test]
async fn invalid_search_and_unsupported_options_are_explicit() {
    let service = service().await;
    let store = service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    for request in [
        SearchRequest::default(),
        SearchRequest {
            max_num_results: Some(0),
            ..query("valid")
        },
        SearchRequest {
            rewrite_query: true,
            ..query("valid")
        },
        SearchRequest {
            ranking_options: Some(RankingOptions {
                ranker: Some(agentic_core::types::vector_stores::Ranker::Neural),
                ..RankingOptions::default()
            }),
            ..query("valid")
        },
    ] {
        assert_eq!(
            service
                .search(std::slice::from_ref(&store.id), &request)
                .await
                .unwrap_err()
                .status_code(),
            400
        );
    }
    assert_eq!(
        service
            .search(
                &[store.id],
                &SearchRequest {
                    search_mode: Some(SearchMode::Semantic),
                    ..query("coral")
                }
            )
            .await
            .unwrap_err()
            .status_code(),
        503
    );
}

#[tokio::test]
async fn file_search_persistence_schema_is_available() {
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let tables: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'file_search_files'")
            .fetch_one(pool.as_ref())
            .await
            .unwrap();
    assert_eq!(tables, 1, "durable uploaded file storage must be migrated");
}

async fn attach_text(
    service: &FileSearchService,
    store_id: &str,
    filename: &str,
    text: &str,
    attributes: FileAttributes,
) -> FileObject {
    let file = service
        .upload_file(filename, "text/plain", "assistants", text.as_bytes().to_vec())
        .await
        .unwrap();
    service
        .attach_file(
            store_id,
            AttachFileRequest {
                file_id: file.id.clone(),
                attributes,
                chunking_strategy: None,
            },
        )
        .await
        .unwrap();
    file
}

#[tokio::test]
async fn filters_global_limits_and_duplicate_stores_do_not_leak_other_files() {
    let service = service().await;
    let first = service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    let second = service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    let allowed: FileAttributes = serde_json::from_str(r#"{"team":"ocean","year":2026,"published":true}"#).unwrap();
    let excluded: FileAttributes = serde_json::from_str(r#"{"team":"private","year":2020,"published":false}"#).unwrap();
    let file = attach_text(
        &service,
        &first.id,
        "ocean.txt",
        "coral habitat conservation",
        allowed.clone(),
    )
    .await;
    service
        .attach_file(
            &second.id,
            AttachFileRequest {
                file_id: file.id.clone(),
                attributes: allowed,
                chunking_strategy: None,
            },
        )
        .await
        .unwrap();
    attach_text(
        &service,
        &second.id,
        "secret.txt",
        "coral coral coral confidential",
        excluded,
    )
    .await;
    let request = SearchRequest {query: SearchQuery::Texts(vec!["coral".into(), "conservation".into()]), filters: Some(serde_json::from_str(r#"{"type":"and","filters":[{"type":"eq","key":"team","value":"ocean"},{"type":"or","filters":[{"type":"gte","key":"year","value":2025},{"type":"eq","key":"published","value":true}]}]}"#).unwrap()), max_num_results: Some(1), ..SearchRequest::default()};
    let results = service
        .search(&[first.id.clone(), second.id.clone(), second.id], &request)
        .await
        .unwrap();
    assert_eq!(results.data.len(), 1);
    assert_eq!(results.data[0].file_id, file.id);
    assert_eq!(results.data[0].filename, "ocean.txt");
    assert_eq!(
        results.data[0].attributes.get("team"),
        Some(&AttributeValue::String("ocean".into()))
    );
    assert!(
        service
            .search(&[first.id], &query("unrelated"))
            .await
            .unwrap()
            .data
            .is_empty()
    );
}

#[tokio::test]
async fn attachment_conflicts_detachment_and_pagination_are_consistent() {
    let service = service().await;
    let store = service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    let file = attach_text(&service, &store.id, "a.txt", "first coral", FileAttributes::default()).await;
    assert_eq!(
        service
            .attach_file(
                &store.id,
                AttachFileRequest {
                    file_id: file.id.clone(),
                    ..AttachFileRequest::default()
                }
            )
            .await
            .unwrap_err()
            .status_code(),
        409
    );
    attach_text(&service, &store.id, "b.txt", "second coral", FileAttributes::default()).await;
    attach_text(&service, &store.id, "c.txt", "third coral", FileAttributes::default()).await;
    let first = service
        .list_files(&ListParams {
            limit: Some(2),
            order: Some(ListOrder::Asc),
            ..ListParams::default()
        })
        .await
        .unwrap();
    assert!(first.has_more);
    assert_eq!(first.first_id.as_deref(), Some(file.id.as_str()));
    let second = service
        .list_files(&ListParams {
            limit: Some(2),
            order: Some(ListOrder::Asc),
            after: first.last_id,
            ..ListParams::default()
        })
        .await
        .unwrap();
    assert!(!second.has_more);
    assert_eq!(second.data.len(), 1);
    assert_eq!(second.data[0].filename, "c.txt");
    assert_eq!(service.get_vector_store(&store.id).await.unwrap().file_counts.total, 3);
    service.detach_file(&store.id, &file.id).await.unwrap();
    assert!(service.get_file(&file.id).await.is_ok());
    assert_eq!(service.get_vector_store(&store.id).await.unwrap().file_counts.total, 2);
    assert_eq!(
        service
            .get_vector_store_file(&store.id, &file.id)
            .await
            .unwrap_err()
            .status_code(),
        404
    );
    service.delete_vector_store(&store.id).await.unwrap();
    assert!(service.get_file(&file.id).await.is_ok());
    assert_eq!(
        service
            .search(&[store.id], &query("coral"))
            .await
            .unwrap_err()
            .status_code(),
        404
    );
}

#[tokio::test]
async fn failed_initial_ingestion_publishes_neither_store_nor_chunks() {
    let service = service().await;
    let file = service
        .upload_file("empty.txt", "text/plain", "assistants", b"   ".to_vec())
        .await
        .unwrap();
    assert!(
        service
            .create_vector_store(CreateVectorStoreRequest {
                file_ids: vec![file.id.clone()],
                ..CreateVectorStoreRequest::default()
            })
            .await
            .is_err()
    );
    assert!(
        service
            .list_vector_stores(&ListParams::default())
            .await
            .unwrap()
            .data
            .is_empty()
    );
    let store = service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    assert!(
        service
            .attach_file(
                &store.id,
                AttachFileRequest {
                    file_id: file.id,
                    ..AttachFileRequest::default()
                }
            )
            .await
            .is_err()
    );
    assert_eq!(service.get_vector_store(&store.id).await.unwrap().file_counts.total, 0);
    assert!(
        service
            .list_vector_store_files(&store.id, &ListParams::default())
            .await
            .unwrap()
            .data
            .is_empty()
    );
}

#[test]
fn filter_types_and_recursive_limits_are_enforced() {
    for filter in [
        r#"{"type":"eq","key":"a","value":[1]}"#,
        r#"{"type":"gt","key":"a","value":true}"#,
        r#"{"type":"in","key":"a","value":1}"#,
        r#"{"type":"or","filters":[]}"#,
    ] {
        let filter: SearchFilter = serde_json::from_str(filter).unwrap();
        assert!(
            SearchRequest {
                filters: Some(filter),
                ..query("anything")
            }
            .validate()
            .is_err()
        );
    }
    let mut filter: SearchFilter = serde_json::from_str(r#"{"type":"eq","key":"a","value":1}"#).unwrap();
    for _ in 0..10 {
        filter = SearchFilter::Compound(CompoundFilter {
            operator: CompoundOperator::And,
            filters: vec![filter],
        });
    }
    assert!(
        SearchRequest {
            filters: Some(filter),
            ..query("anything")
        }
        .validate()
        .is_err()
    );
    assert!(
        serde_json::from_str::<AttachFileRequest>(r#"{"file_id":"file-1","options":{"contextual":true}}"#).is_err()
    );
}

#[derive(Clone, Copy)]
enum ProviderMode {
    Good,
    DuplicateIndex,
    WrongDimensions,
    Fail,
    Wait,
}
#[derive(Clone)]
struct ProviderState {
    mode: Arc<std::sync::Mutex<ProviderMode>>,
    started: Arc<tokio::sync::Notify>,
}
#[derive(serde::Deserialize)]
struct EmbeddingInput {
    model: String,
    input: Vec<String>,
}

async fn provider(
    axum::extract::State(state): axum::extract::State<ProviderState>,
    axum::Json(input): axum::Json<EmbeddingInput>,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    let mode = *state.mode.lock().unwrap();
    if matches!(mode, ProviderMode::Wait) {
        state.started.notify_one();
        std::future::pending::<()>().await;
    }
    if matches!(mode, ProviderMode::Fail) {
        return (
            axum::http::StatusCode::BAD_GATEWAY,
            axum::Json(serde_json::json!({"error":"secret-api-key-private-provider-response"})),
        );
    }
    let data: Vec<_> = input.input.iter().enumerate().map(|(index, text)| {
        let vector = if matches!(mode, ProviderMode::WrongDimensions) {vec![1.0, 0.0, 0.0]} else if text.contains("coral") || text.contains("aquatic") {vec![1.0, 0.0]} else {vec![0.0, 1.0]};
        serde_json::json!({"index": if matches!(mode, ProviderMode::DuplicateIndex) {1} else {index}, "embedding":vector})
    }).collect();
    (
        axum::http::StatusCode::OK,
        axum::Json(serde_json::json!({"model":input.model,"data":data})),
    )
}

async fn embedding_service() -> (
    TestService,
    ProviderState,
    tokio::task::JoinHandle<()>,
    Arc<agentic_core::storage::DbPool>,
    FileSearchConfig,
) {
    let state = ProviderState {
        mode: Arc::new(std::sync::Mutex::new(ProviderMode::Good)),
        started: Arc::new(tokio::sync::Notify::new()),
    };
    let app = axum::Router::new()
        .route("/v1/embeddings", axum::routing::post(provider))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let files = tempfile::tempdir().unwrap();
    let config = FileSearchConfig {
        files_storage_dir: Some(files.path().to_owned()),
        sqlite_vec_extension_path: None,
        embedding_base_url: Some(format!("http://{addr}/v1")),
        embedding_model: Some("fixture".into()),
        embedding_api_key: Some("never-log-this-key".into()),
        ..FileSearchConfig::default()
    };
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let service = FileSearchService::new(pool.clone(), Arc::new(reqwest::Client::new()), config.clone()).unwrap();
    (TestService { service, _files: files }, state, task, pool, config)
}

#[tokio::test]
async fn semantic_retrieval_matches_without_lexical_overlap_and_hybrid_obeys_weights() {
    let (service, _, task, _, _) = embedding_service().await;
    let store = service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    let coral = attach_text(
        &service,
        &store.id,
        "coral.txt",
        "coral reefs",
        FileAttributes::default(),
    )
    .await;
    attach_text(&service, &store.id, "sky.txt", "blue clouds", FileAttributes::default()).await;
    let semantic = SearchRequest {
        search_mode: Some(SearchMode::Semantic),
        ..query("aquatic")
    };
    let result = service
        .search(std::slice::from_ref(&store.id), &semantic)
        .await
        .unwrap();
    assert_eq!(result.data.len(), 1);
    assert_eq!(result.data[0].file_id, coral.id);
    assert!((result.data[0].score - 1.0).abs() < f64::EPSILON);
    assert!(
        service
            .search(
                std::slice::from_ref(&store.id),
                &SearchRequest {
                    search_mode: Some(SearchMode::Keyword),
                    ..query("aquatic")
                }
            )
            .await
            .unwrap()
            .data
            .is_empty()
    );
    let hybrid = SearchRequest {
        search_mode: Some(SearchMode::Hybrid),
        ranking_options: Some(RankingOptions {
            hybrid_search: Some(HybridSearchOptions {
                embedding_weight: Some(1.0),
                text_weight: Some(0.0),
            }),
            ..RankingOptions::default()
        }),
        ..query("aquatic")
    };
    assert_eq!(
        service.search(&[store.id], &hybrid).await.unwrap().data[0].file_id,
        coral.id
    );
    task.abort();
}

#[tokio::test]
async fn embedding_failures_and_cancellation_never_publish_partial_ingestion() {
    let (service, state, task, _, _) = embedding_service().await;
    let store = service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    let file = service
        .upload_file("coral.txt", "text/plain", "assistants", b"coral ecosystems".to_vec())
        .await
        .unwrap();
    for mode in [ProviderMode::DuplicateIndex, ProviderMode::Fail] {
        *state.mode.lock().unwrap() = mode;
        let error = service
            .attach_file(
                &store.id,
                AttachFileRequest {
                    file_id: file.id.clone(),
                    ..AttachFileRequest::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.status_code(), 502);
        assert!(!error.public_message().contains("secret"));
        assert!(!format!("{error:?}").contains("never-log-this-key"));
        assert_eq!(service.get_vector_store(&store.id).await.unwrap().file_counts.total, 0);
    }
    *state.mode.lock().unwrap() = ProviderMode::Wait;
    let work_service = service.clone();
    let store_id = store.id.clone();
    let work = tokio::spawn(async move {
        work_service
            .attach_file(
                &store_id,
                AttachFileRequest {
                    file_id: file.id,
                    ..AttachFileRequest::default()
                },
            )
            .await
    });
    state.started.notified().await;
    work.abort();
    assert!(work.await.unwrap_err().is_cancelled());
    assert!(
        service
            .list_vector_store_files(&store.id, &ListParams::default())
            .await
            .unwrap()
            .data
            .is_empty()
    );
    assert!(
        service
            .search(
                &[store.id],
                &SearchRequest {
                    search_mode: Some(SearchMode::Keyword),
                    ..query("coral")
                }
            )
            .await
            .unwrap()
            .data
            .is_empty()
    );
    task.abort();
}

#[tokio::test]
async fn embedding_identity_and_dimensions_survive_restart() {
    let (service, state, task, pool, mut config) = embedding_service().await;
    let store = service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    attach_text(
        &service,
        &store.id,
        "coral.txt",
        "coral ecosystems",
        FileAttributes::default(),
    )
    .await;
    *state.mode.lock().unwrap() = ProviderMode::WrongDimensions;
    assert_eq!(
        service
            .search(std::slice::from_ref(&store.id), &query("aquatic"))
            .await
            .unwrap_err()
            .status_code(),
        502
    );
    config.embedding_model = Some("other-model".into());
    let restarted = FileSearchService::new(pool, Arc::new(reqwest::Client::new()), config).unwrap();
    assert_eq!(
        restarted
            .search(std::slice::from_ref(&store.id), &query("aquatic"))
            .await
            .unwrap_err()
            .status_code(),
        409
    );
    assert_eq!(
        restarted
            .search(
                &[store.id],
                &SearchRequest {
                    search_mode: Some(SearchMode::Keyword),
                    ..query("coral")
                }
            )
            .await
            .unwrap()
            .data
            .len(),
        1
    );
    task.abort();
}

#[cfg(feature = "file-search-pdf")]
fn text_pdf(text: &str) -> Vec<u8> {
    let stream = format!("BT /F1 12 Tf 72 700 Td ({text}) Tj ET");
    let objects = ["<< /Type /Catalog /Pages 2 0 R >>".to_owned(), "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_owned(), format!("<< /Length {} >>\nstream\n{stream}\nendstream", stream.len()), "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned()];
    let mut document = "%PDF-1.4\n".to_owned();
    let mut offsets = vec![0usize];
    for (index, object) in objects.iter().enumerate() {
        offsets.push(document.len());
        write!(document, "{} 0 obj\n{object}\nendobj\n", index + 1).unwrap();
    }
    let xref = document.len();
    write!(document, "xref\n0 {}\n0000000000 65535 f \n", offsets.len()).unwrap();
    for offset in offsets.iter().skip(1) {
        writeln!(document, "{offset:010} 00000 n ").unwrap();
    }
    write!(
        document,
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
        offsets.len()
    )
    .unwrap();
    document.into_bytes()
}

#[tokio::test]
#[cfg(feature = "file-search-pdf")]
async fn pdf_text_is_extracted_and_original_pdf_remains_durable() {
    let service = service().await;
    let bytes = text_pdf("Coral ecosystems protect coastal biodiversity.");
    let file = service
        .upload_file("research.pdf", "application/pdf", "assistants", bytes.clone())
        .await
        .unwrap();
    let store = service
        .create_vector_store(CreateVectorStoreRequest {
            file_ids: vec![file.id.clone()],
            ..CreateVectorStoreRequest::default()
        })
        .await
        .unwrap();
    let result = service.search(&[store.id], &query("biodiversity")).await.unwrap();
    assert_eq!(result.data.len(), 1);
    assert_eq!(result.data[0].filename, "research.pdf");
    assert!(result.data[0].content[0].text.contains("Coral ecosystems"));
    assert_eq!(service.file_content(&file.id).await.unwrap(), bytes);
}

#[tokio::test]
async fn database_failure_mid_publication_rolls_back_attachment_and_earlier_chunks() {
    let files = tempfile::tempdir().unwrap();
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let service = FileSearchService::new(pool.clone(), Arc::new(reqwest::Client::new()), file_config(&files)).unwrap();
    let store = service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    let text = "coral habitat conservation ".repeat(300);
    let file = service
        .upload_file("large.txt", "text/plain", "assistants", text.into_bytes())
        .await
        .unwrap();
    sqlx::raw_sql("CREATE TRIGGER reject_second_chunk BEFORE INSERT ON file_search_chunks WHEN NEW.chunk_index = 1 BEGIN SELECT RAISE(ABORT, 'injected publication failure'); END;").execute(pool.as_ref()).await.unwrap();
    let error = service
        .attach_file(
            &store.id,
            AttachFileRequest {
                file_id: file.id,
                chunking_strategy: Some(ChunkingStrategy::Static {
                    config: StaticChunking {
                        max_chunk_size_tokens: 100,
                        chunk_overlap_tokens: 0,
                    },
                }),
                ..AttachFileRequest::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), 500);
    let chunks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_search_chunks")
        .fetch_one(pool.as_ref())
        .await
        .unwrap();
    let attachments: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_search_attachments")
        .fetch_one(pool.as_ref())
        .await
        .unwrap();
    assert_eq!(chunks, 0);
    assert_eq!(attachments, 0);
    assert_eq!(service.get_vector_store(&store.id).await.unwrap().file_counts.total, 0);
}

#[test]
fn ogx_vector_mode_alias_and_secret_safe_debug_are_supported() {
    assert_eq!(
        serde_json::from_str::<SearchMode>("\"vector\"").unwrap(),
        SearchMode::Semantic
    );
    let config = FileSearchConfig {
        files_storage_dir: None,
        sqlite_vec_extension_path: None,
        embedding_base_url: Some("https://private.example/v1".into()),
        embedding_model: Some("model".into()),
        embedding_api_key: Some("secret-credential".into()),
        ..FileSearchConfig::default()
    };
    assert!(!format!("{config:?}").contains("secret-credential"));
}

#[tokio::test]
async fn uploaded_bytes_and_search_survive_closing_and_reopening_database_pool() {
    let files = tempfile::tempdir().unwrap();
    let path = std::env::temp_dir().join(format!("file-search-restart-{}.db", uuid::Uuid::now_v7()));
    let url = format!("sqlite://{}", path.display());
    let pool = create_pool_with_schema(Some(&url)).await.unwrap();
    let service = FileSearchService::new(pool.clone(), Arc::new(reqwest::Client::new()), file_config(&files)).unwrap();
    let store = service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    let file = attach_text(
        &service,
        &store.id,
        "persistent.txt",
        "coral persisted across connections",
        FileAttributes::default(),
    )
    .await;
    drop(service);
    pool.close().await;
    drop(pool);
    let reopened = create_pool_with_schema(Some(&url)).await.unwrap();
    let service =
        FileSearchService::new(reopened.clone(), Arc::new(reqwest::Client::new()), file_config(&files)).unwrap();
    assert_eq!(
        service.file_content(&file.id).await.unwrap(),
        b"coral persisted across connections"
    );
    assert_eq!(
        service.search(&[store.id], &query("coral")).await.unwrap().data[0].file_id,
        file.id
    );
    drop(service);
    reopened.close().await;
    drop(reopened);
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn score_threshold_and_global_result_limit_apply_after_multiquery_merge() {
    let service = service().await;
    let store = service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    attach_text(
        &service,
        &store.id,
        "a.txt",
        "coral ecosystems",
        FileAttributes::default(),
    )
    .await;
    attach_text(
        &service,
        &store.id,
        "b.txt",
        "marine conservation",
        FileAttributes::default(),
    )
    .await;
    let request = SearchRequest {
        query: SearchQuery::Texts(vec!["coral".into(), "marine".into()]),
        max_num_results: Some(1),
        ..SearchRequest::default()
    };
    assert_eq!(
        service
            .search(std::slice::from_ref(&store.id), &request)
            .await
            .unwrap()
            .data
            .len(),
        1
    );
    let request = SearchRequest {
        ranking_options: Some(RankingOptions {
            score_threshold: Some(1.0),
            ..RankingOptions::default()
        }),
        ..request
    };
    assert!(service.search(&[store.id], &request).await.unwrap().data.is_empty());
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL pointing to an isolated PostgreSQL database"]
async fn postgres_file_search_persists_paginates_and_cascades_deletion() {
    let files = tempfile::tempdir().unwrap();
    let url = std::env::var("TEST_POSTGRES_URL").expect("TEST_POSTGRES_URL must be set");
    let pool = create_pool_with_schema(Some(&url)).await.unwrap();
    let service = FileSearchService::new(pool.clone(), Arc::new(reqwest::Client::new()), file_config(&files)).unwrap();
    let store = service
        .create_vector_store(CreateVectorStoreRequest {
            name: Some("PostgreSQL file search verification".into()),
            ..CreateVectorStoreRequest::default()
        })
        .await
        .unwrap();
    let file = attach_text(
        &service,
        &store.id,
        "postgres.txt",
        "coral survives persistent PostgreSQL storage",
        FileAttributes::default(),
    )
    .await;
    let other = attach_text(
        &service,
        &store.id,
        "other.txt",
        "marine policy",
        FileAttributes::default(),
    )
    .await;
    let page = service
        .list_vector_store_files(
            &store.id,
            &ListParams {
                limit: Some(1),
                order: Some(ListOrder::Asc),
                ..ListParams::default()
            },
        )
        .await
        .unwrap();
    assert!(page.has_more);
    assert_eq!(page.data[0].id, file.id);
    let next = service
        .list_vector_store_files(
            &store.id,
            &ListParams {
                limit: Some(1),
                order: Some(ListOrder::Asc),
                after: page.last_id,
                ..ListParams::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(next.data[0].id, other.id);
    assert!(!next.has_more);
    assert_eq!(service.get_vector_store(&store.id).await.unwrap().file_counts.total, 2);
    drop(service);
    let restarted = FileSearchService::new(pool, Arc::new(reqwest::Client::new()), file_config(&files)).unwrap();
    assert_eq!(
        restarted
            .search(std::slice::from_ref(&store.id), &query("coral"))
            .await
            .unwrap()
            .data[0]
            .file_id,
        file.id
    );
    restarted.delete_file(&file.id).await.unwrap();
    assert!(
        restarted
            .search(std::slice::from_ref(&store.id), &query("coral"))
            .await
            .unwrap()
            .data
            .is_empty()
    );
    assert_eq!(
        restarted.get_vector_store(&store.id).await.unwrap().file_counts.total,
        1
    );
    restarted.delete_vector_store(&store.id).await.unwrap();
    assert!(restarted.file_content(&other.id).await.is_ok());
    restarted.delete_file(&other.id).await.unwrap();
}

#[tokio::test]
#[cfg(not(feature = "file-search-pdf"))]
async fn pdf_disabled_build_preserves_upload_but_rejects_ingestion() {
    let service = service().await;
    let file = service
        .upload_file("document.pdf", "application/pdf", "assistants", b"%PDF-1.4\n".to_vec())
        .await
        .unwrap();
    let store = service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    let error = service
        .attach_file(
            &store.id,
            AttachFileRequest {
                file_id: file.id.clone(),
                ..AttachFileRequest::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), 400);
    assert!(error.public_message().contains("file-search-pdf"));
    assert_eq!(service.file_content(&file.id).await.unwrap(), b"%PDF-1.4\n");
}

#[tokio::test]
async fn local_files_directory_is_lazy_and_configuration_failures_are_actionable() {
    let parent = tempfile::tempdir().unwrap();
    let directory = parent.path().join("created-on-upload");
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let config = FileSearchConfig {
        files_storage_dir: Some(directory.clone()),
        ..FileSearchConfig::default()
    };
    let service = FileSearchService::new(pool.clone(), Arc::new(reqwest::Client::new()), config).unwrap();
    assert!(!directory.exists());
    assert!(
        service
            .list_files(&ListParams::default())
            .await
            .unwrap()
            .data
            .is_empty()
    );
    assert!(!directory.exists());
    let file = service
        .upload_file("new.txt", "text/plain", "assistants", b"new".to_vec())
        .await
        .unwrap();
    assert!(directory.join(file.id).is_file());
    let invalid_config = FileSearchConfig {
        files_storage_dir: Some("relative".into()),
        ..FileSearchConfig::default()
    };
    assert!(
        FileSearchService::new(pool.clone(), Arc::new(reqwest::Client::new()), invalid_config)
            .unwrap_err()
            .to_string()
            .contains("absolute")
    );
    let blocker = parent.path().join("not-a-directory");
    tokio::fs::write(&blocker, b"file").await.unwrap();
    let config = FileSearchConfig {
        files_storage_dir: Some(blocker.join("files")),
        ..FileSearchConfig::default()
    };
    let service = FileSearchService::new(pool, Arc::new(reqwest::Client::new()), config).unwrap();
    let error = service
        .upload_file("blocked.txt", "text/plain", "assistants", b"blocked".to_vec())
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), 503);
    assert!(error.public_message().contains("permissions"));
    assert!(std::error::Error::source(&error).is_some());
}

#[tokio::test]
#[cfg(feature = "file-search-pdf")]
async fn compressed_pdf_expansion_is_rejected_without_publishing_chunks() {
    let service = service().await;
    let store = service
        .create_vector_store(CreateVectorStoreRequest::default())
        .await
        .unwrap();
    for (count, size) in [(1, 17 * 1024 * 1024), (3, 12 * 1024 * 1024)] {
        let mut document = lopdf::Document::load_mem(&text_pdf("coral")).unwrap();
        let mut content = lopdf::Stream::new(lopdf::Dictionary::new(), vec![b' '; size]);
        content.compress().unwrap();
        assert!(content.content.len() < 100_000);
        document.objects.insert((4, 0), lopdf::Object::Stream(content.clone()));
        for _ in 1..count {
            document.add_object(content.clone());
        }
        let mut pdf = Vec::new();
        document.save_to(&mut pdf).unwrap();
        let file = service
            .upload_file("compressed.pdf", "application/pdf", "assistants", pdf)
            .await
            .unwrap();
        let error = service
            .attach_file(
                &store.id,
                AttachFileRequest {
                    file_id: file.id,
                    ..AttachFileRequest::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                FileSearchError::PdfParse(lopdf::Error::Decompress(
                    lopdf::DecompressError::MemoryLimitExceeded { .. }
                ))
            ),
            "{error:?}"
        );
        assert_eq!(service.get_vector_store(&store.id).await.unwrap().file_counts.total, 0);
    }
}

async fn exercise_file_expiration(database_url: &str) {
    let pool = create_pool_with_schema(Some(database_url)).await.unwrap();
    let files = tempfile::tempdir().unwrap();
    let service = FileSearchService::new(
        pool.clone(),
        Arc::new(reqwest::Client::new()),
        FileSearchConfig {
            files_storage_dir: Some(files.path().to_owned()),
            ..FileSearchConfig::default()
        },
    )
    .unwrap();
    let expired = service
        .upload_file("expiring.txt", "text/plain", "assistants", b"coral".to_vec())
        .await
        .unwrap();
    let retained = service
        .upload_file("retained.txt", "text/plain", "assistants", b"coral".to_vec())
        .await
        .unwrap();
    let store = service
        .create_vector_store(CreateVectorStoreRequest {
            file_ids: vec![expired.id.clone(), retained.id.clone()],
            ..CreateVectorStoreRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(store.file_counts.total, 2);
    assert!(files.path().join(&expired.id).exists());
    sqlx::query("UPDATE file_search_files SET expires_at = $1 WHERE id = $2")
        .bind(1_i64)
        .bind(&expired.id)
        .execute(pool.as_ref())
        .await
        .unwrap();

    assert_eq!(service.get_file(&expired.id).await.unwrap_err().status_code(), 404);
    let listed = service.list_files(&ListParams::default()).await.unwrap();
    assert!(!listed.data.iter().any(|file| file.id == expired.id));
    assert!(listed.data.iter().any(|file| file.id == retained.id));
    assert_eq!(service.get_vector_store(&store.id).await.unwrap().file_counts.total, 1);
    let results = service
        .search(
            std::slice::from_ref(&store.id),
            &SearchRequest {
                query: SearchQuery::Text("coral".into()),
                ..SearchRequest::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(results.data.len(), 1);
    assert_eq!(results.data[0].file_id, retained.id);
    assert!(
        files.path().join(&expired.id).exists(),
        "visibility must not wait for blob deletion"
    );

    service.cleanup_expired_files().await.unwrap();
    assert!(!files.path().join(&expired.id).exists());
    assert!(files.path().join(&retained.id).exists());
    service.delete_file(&retained.id).await.unwrap();
    service.delete_vector_store(&store.id).await.unwrap();
}

#[tokio::test]
async fn expired_uploads_are_hidden_before_blob_reclamation() {
    exercise_file_expiration("sqlite::memory:").await;
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL pointing to an isolated PostgreSQL database"]
async fn postgres_expired_uploads_are_hidden_before_blob_reclamation() {
    exercise_file_expiration(&std::env::var("TEST_POSTGRES_URL").unwrap()).await;
}

#[tokio::test]
async fn files_default_list_exceeds_the_previous_twenty_item_page() {
    let service = service().await;
    for _ in 0..21 {
        service
            .upload_file("page.txt", "text/plain", "user_data", b"page".to_vec())
            .await
            .unwrap();
    }
    let page = service.list_files(&ListParams::default()).await.unwrap();
    assert_eq!(page.data.len(), 21);
    assert!(!page.has_more);
}
