//! File upload, retrieval, and deletion operations.

use std::time::Duration;

use super::{
    Arc, Collection, DeleteObject, FileObject, FileSearchError, FileSearchService, ListParams, ListResponse,
    MAX_BUFFERED_FILE_BYTES, OwnedSemaphorePermit, decode_content, deleted, invalid, page, validate_cursors,
    validate_file_id,
};
use crate::storage::file_search::{StoredFileContent, UploadedFile};

mod transfer;
pub use transfer::{FileDownload, FileUpload};

const FILE_LIST_LIMIT: usize = 10_000;
const EXPIRATION_BATCH_SIZE: i64 = 100;
const UPLOAD_LEASE_SECONDS: i64 = 60;
const UPLOAD_RENEW_INTERVAL: Duration = Duration::from_secs(20);

/// A Files API request the recorded responses reject: `invalid_request_error`, `code: null`.
fn rejected(message: impl Into<String>, param: Option<&'static str>) -> FileSearchError {
    FileSearchError::FileRejected {
        message: message.into(),
        param,
    }
}

/// The recorded response reports any unusable ID as a missing file, whatever the lookup failed with.
fn file_lookup_error(error: FileSearchError, id: &str, param: &'static str) -> FileSearchError {
    match error {
        FileSearchError::NotFound(_) | FileSearchError::InvalidRequest(_) | FileSearchError::FileNotFound { .. } => {
            FileSearchError::FileNotFound {
                id: id.to_owned(),
                param,
            }
        }
        error => error,
    }
}

fn lease_deadline() -> i64 {
    chrono::Utc::now().timestamp() + UPLOAD_LEASE_SECONDS
}

impl FileSearchService {
    /// # Errors
    /// Returns pagination validation, missing cursor, or storage errors.
    pub async fn list_files(&self, params: &ListParams) -> Result<ListResponse<FileObject>, FileSearchError> {
        validate_cursors(params)?;
        if params.filter.is_some() {
            return Err(rejected(
                "filter applies only to vector store file lists",
                Some("filter"),
            ));
        }
        let limit = params.limit.unwrap_or(FILE_LIST_LIMIT);
        if !(1..=FILE_LIST_LIMIT).contains(&limit) {
            return invalid("limit must be between 1 and 10000");
        }
        let params = ListParams {
            limit: Some(limit),
            ..params.clone()
        };
        for (cursor, param) in [(params.after.as_deref(), "after"), (params.before.as_deref(), "before")] {
            if let Some(cursor) = cursor {
                self.get_file(cursor)
                    .await
                    .map_err(|error| file_lookup_error(error, cursor, param))?;
            }
        }
        Ok(page(
            self.storage.list_files(&params).await?,
            &params,
            |file: &FileObject| &file.id,
        ))
    }

    /// # Errors
    /// Returns not-found or storage errors.
    pub async fn get_file(&self, id: &str) -> Result<FileObject, FileSearchError> {
        validate_file_id(id).map_err(|error| file_lookup_error(error, id, "id"))?;
        self.storage
            .file_object(id)
            .await
            .map_err(|error| file_lookup_error(error, id, "id"))
    }

    /// # Errors
    /// Returns not-found, resource-limit, or storage errors.
    pub async fn file_content(&self, id: &str) -> Result<Vec<u8>, FileSearchError> {
        let permit = self.permit()?;
        validate_file_id(id).map_err(|error| file_lookup_error(error, id, "id"))?;
        let file = self
            .storage
            .file(id)
            .await
            .map_err(|error| file_lookup_error(error, id, "id"))?;
        self.read_content(id, file.object.bytes, file.content, permit).await
    }

    pub(crate) async fn buffered_public_download(&self, id: &str) -> Result<Vec<u8>, FileSearchError> {
        let permit = self.permit()?;
        let file = self.file_for_download(id).await?;
        self.read_content(id, file.object.bytes, file.content, permit).await
    }

    async fn file_for_download(&self, id: &str) -> Result<UploadedFile, FileSearchError> {
        validate_file_id(id).map_err(|error| file_lookup_error(error, id, "id"))?;
        let file = self
            .storage
            .file(id)
            .await
            .map_err(|error| file_lookup_error(error, id, "id"))?;
        if file.object.purpose != "vision" {
            return Err(rejected(
                format!("Not allowed to download files of purpose: {}", file.object.purpose),
                None,
            ));
        }
        Ok(file)
    }

    /// Atomically deletes metadata, attachments, and chunks, then removes the local blob.
    ///
    /// # Errors
    /// Returns not-found or storage errors.
    pub async fn delete_file(&self, id: &str) -> Result<DeleteObject, FileSearchError> {
        validate_file_id(id).map_err(|error| file_lookup_error(error, id, "id"))?;
        let permit = self.permit()?;
        let storage = self.storage.clone();
        let files = self.files.clone();
        let id = id.to_owned();
        // Once deletion starts, finish SQL cascading deletion and blob cleanup
        // even if the caller disconnects. The repository records a durable
        // cleanup marker in the same transaction as metadata deletion.
        tokio::spawn(async move {
            let _permit = permit;
            let (needs_blob_cleanup, cleanup_token) =
                match storage.file(&id).await {
                    Ok(file) => {
                        storage.delete(Collection::Files, &id, None).await?;
                        if matches!(file.content, StoredFileContent::Blob) {
                            (true, storage.pending_blob_cleanup(&id).await?)
                        } else {
                            (false, None)
                        }
                    }
                    Err(FileSearchError::NotFound(_)) => (
                        true,
                        Some(storage.pending_blob_cleanup(&id).await?.ok_or_else(|| {
                            FileSearchError::FileNotFound {
                                id: id.clone(),
                                param: "id",
                            }
                        })?),
                    ),
                    Err(error) => return Err(file_lookup_error(error, &id, "id")),
                };
            if needs_blob_cleanup {
                // Reconciliation may have removed the marker and bytes after metadata deletion.
                // Blob removal is idempotent, so missing marker is still a successful deletion.
                files.remove(&id).await?;
                if let Some(cleanup_token) = cleanup_token {
                    storage.complete_blob_cleanup(&id, &cleanup_token).await?;
                }
            }
            Ok(deleted(&id, "file"))
        })
        .await?
    }

    /// Removes one batch of due files and replays durable blob deletion intents.
    ///
    /// # Errors
    /// Returns storage or blob removal errors, leaving markers for retry.
    pub async fn cleanup_expired_files(&self) -> Result<(), FileSearchError> {
        let sweep = async {
            let now = chrono::Utc::now().timestamp();
            for id in self.storage.expired_file_ids(EXPIRATION_BATCH_SIZE, now).await? {
                match self.storage.delete(Collection::Files, &id, None).await {
                    Ok(()) | Err(FileSearchError::NotFound(_)) => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        }
        .await;
        let reconciled = self.reconcile_blob_cleanup().await;
        sweep.and(reconciled)
    }

    /// Reconciles durable blob intents after a restart. A live metadata row
    /// owns its blob; otherwise the orphaned bytes are removed idempotently.
    /// Claimed uploads retain a tombstone because an expired publisher may
    /// still complete an in-flight write after this pass.
    ///
    /// # Errors
    /// Returns storage or blob removal errors, leaving the marker for retry.
    pub async fn reconcile_blob_cleanup(&self) -> Result<(), FileSearchError> {
        let now = chrono::Utc::now().timestamp();
        loop {
            let batch = self.storage.blob_cleanup_batch(100, now).await?;
            if batch.is_empty() {
                return Ok(());
            }
            for id in &batch {
                let owner_token = uuid::Uuid::now_v7().to_string();
                if !self
                    .storage
                    .claim_blob_cleanup(id, &owner_token, now, lease_deadline())
                    .await?
                {
                    continue;
                }
                match self.storage.file_object(id).await {
                    Ok(_) => {}
                    Err(FileSearchError::NotFound(_)) => self.files.remove(id).await?,
                    Err(error) => return Err(error),
                }
                self.storage.complete_blob_cleanup(id, &owner_token).await?;
            }
        }
    }

    pub(super) async fn read_content(
        &self,
        id: &str,
        expected_bytes: i64,
        content: StoredFileContent,
        permit: Arc<OwnedSemaphorePermit>,
    ) -> Result<Vec<u8>, FileSearchError> {
        match content {
            StoredFileContent::Blob => {
                let files = self.files.clone();
                let id = id.to_owned();
                tokio::spawn(async move {
                    let _permit = permit;
                    files.read(&id, expected_bytes, MAX_BUFFERED_FILE_BYTES).await
                })
                .await?
            }
            StoredFileContent::LegacyInlineBase64(legacy) => {
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    decode_content(&legacy)
                })
                .await?
            }
        }
    }
}
