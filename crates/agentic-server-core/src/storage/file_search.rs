//! Portable persistence for durable file search. Ingestion is published in one transaction.

use std::sync::Arc;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio_util::sync::CancellationToken;

use super::DbPool;
pub use super::models::file_search::StoredVectorStore;
use super::models::file_search::{self as model, blob_cleanup, lifecycle};
use crate::types::file_search::{
    FileAttributes, FileObject, FileSearchError, ListParams, SearchFilter, VectorStoreFileObject, VectorStoreObject,
    cancelled_upload_error,
};
use crate::utils::common::utcnow_str;

pub(crate) const MAX_CORPUS_BYTES: i64 = 64 * 1024 * 1024;
// The indexed provider does not load every vector into memory for normal search.
pub(crate) const SQLITE_VEC_MAX_CORPUS_BYTES: i64 = 256 * 1024 * 1024;
pub(crate) const MAX_CORPUS_CHUNKS: i64 = 10_000;

/// The default SQL-backed file metadata and exact chunk repository.
#[derive(Clone)]
pub struct FileSearchStorage {
    #[cfg(test)]
    pub(crate) batch_test_hooks: Arc<std::sync::OnceLock<Arc<model::batches::BatchTestHooks>>>,
    pool: Arc<DbPool>,
}

/// File metadata returned to the ingestion layer. Older inline uploads retain
/// their base64 payload until they are migrated to a blob store.
pub struct UploadedFile {
    pub object: FileObject,
    pub content_type: String,
    pub content: StoredFileContent,
}

/// Where an upload's bytes live. Inline content exists only for older data.
pub enum StoredFileContent {
    Blob,
    LegacyInlineBase64(String),
}

/// Whether a failed metadata publication permits deleting the uploaded blob.
#[derive(Debug)]
pub enum FilePublicationFailure {
    SafeToRemove(FileSearchError),
    // A lost connection during COMMIT can leave the outcome unknown. Keeping
    // the blob prevents a successfully committed row from losing its content.
    Indeterminate(FileSearchError),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredChunk {
    pub file_id: String,
    pub filename: String,
    pub chunk_index: usize,
    pub text: String,
    pub embedding: Option<Vec<f64>>,
    pub attributes: crate::types::file_search::FileAttributes,
}

/// Identifies the attachment revision that contributed a ranked passage.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, sqlx::FromRow)]
pub struct ChunkOrigin {
    pub store_id: String,
    pub file_id: String,
    pub chunk_index: i64,
    pub generation: String,
}

pub(crate) struct RetrievedChunk {
    pub origin: ChunkOrigin,
    pub chunk: StoredChunk,
}

pub struct PreparedAttachment {
    pub object: VectorStoreFileObject,
    pub chunks: Vec<StoredChunk>,
    pub dimensions: i64,
    pub parsed_content: String,
}

#[derive(Clone, Copy)]
pub enum Collection {
    Files,
    Stores,
    Attachments,
}

impl Collection {
    pub(crate) const fn table(self) -> &'static str {
        match self {
            Self::Files => "file_search_files",
            Self::Stores => "file_search_stores",
            Self::Attachments => "file_search_attachments",
        }
    }

    pub(crate) const fn id(self) -> &'static str {
        if matches!(self, Self::Attachments) {
            "file_id"
        } else {
            "id"
        }
    }
}

impl FileSearchStorage {
    /// Creates the default SQL file search repository.
    #[must_use]
    pub fn new(pool: Arc<DbPool>) -> Self {
        Self {
            pool,
            #[cfg(test)]
            batch_test_hooks: Arc::default(),
        }
    }

    pub(crate) fn db_pool(&self) -> &DbPool {
        &self.pool
    }

    pub(crate) async fn upload(
        &self,
        file: &FileObject,
        content_type: &str,
        owner_token: &str,
        cancelled: &CancellationToken,
    ) -> Result<(), FilePublicationFailure> {
        let data = serde_json::to_string(file).map_err(|error| FilePublicationFailure::SafeToRemove(error.into()))?;
        let mut tx = tokio::select! {
            biased;
            () = cancelled.cancelled() => return Err(FilePublicationFailure::SafeToRemove(cancelled_upload_error())),
            result = self.pool.begin() => result.map_err(|error| FilePublicationFailure::SafeToRemove(error.into()))?,
        };
        // Lock the upload intent through metadata publication. A recovery
        // claimant must wait for this transaction and cannot fence it halfway
        // between the metadata insert and intent removal.
        let leased = blob_cleanup::refresh_upload_lease(&mut *tx, &file.id, owner_token, utcnow_str() + 60).await;
        if let Err(error) = check_upload_row(leased) {
            let _ = tx.rollback().await;
            return Err(FilePublicationFailure::SafeToRemove(error));
        }
        let inserted = tokio::select! {
            biased;
            () = cancelled.cancelled() => Err(cancelled_upload_error()),
            result = model::insert_file_if_owned_in_tx(&mut tx, file, &data, content_type, owner_token) => {
                result.map_err(FileSearchError::from)
            }
        };
        let inserted = inserted.and_then(|rows| {
            if cancelled.is_cancelled() {
                Err(cancelled_upload_error())
            } else if rows == 0 {
                Err(upload_ownership_expired())
            } else {
                Ok(())
            }
        });
        if let Err(error) = inserted {
            if let Err(rollback) = tx.rollback().await {
                tracing::warn!(%rollback, "file metadata rollback failed; connection will be discarded");
            }
            return Err(FilePublicationFailure::SafeToRemove(error));
        }
        let cleared = blob_cleanup::delete_upload_intent_in_tx(&mut tx, &file.id, owner_token).await;
        if let Err(error) = check_upload_row(cleared) {
            let _ = tx.rollback().await;
            return Err(FilePublicationFailure::SafeToRemove(error));
        }
        // Complete COMMIT even if the caller cancels at this point. The owned
        // operation task preserves the blob whenever the outcome is uncertain.
        tx.commit()
            .await
            .map_err(|error| FilePublicationFailure::Indeterminate(error.into()))
    }

    pub(crate) async fn file(&self, id: &str) -> Result<UploadedFile, FileSearchError> {
        let row = model::get_file_row(&self.pool, id)
            .await?
            .ok_or_else(|| FileSearchError::NotFound("File not found".into()))?;
        Ok(UploadedFile {
            object: serde_json::from_str(&row.0)?,
            content_type: row.1,
            content: if row.2.is_empty() {
                StoredFileContent::Blob
            } else {
                StoredFileContent::LegacyInlineBase64(row.2)
            },
        })
    }

    pub(crate) async fn file_object(&self, id: &str) -> Result<FileObject, FileSearchError> {
        let data = model::get_data(&self.pool, Collection::Files, id)
            .await?
            .ok_or_else(|| FileSearchError::NotFound("File not found".into()))?;
        Ok(serde_json::from_str(&data)?)
    }

    pub(crate) async fn store(&self, id: &str) -> Result<StoredVectorStore, FileSearchError> {
        model::get_store(&self.pool, id)
            .await?
            .ok_or_else(|| FileSearchError::NotFound("Vector store not found".into()))
    }

    pub(crate) async fn store_object(&self, id: &str) -> Result<VectorStoreObject, FileSearchError> {
        lifecycle::store_objects(&self.pool, &[id])
            .await?
            .remove(id)
            .ok_or_else(|| FileSearchError::NotFound("Vector store not found".into()))
    }

    pub(crate) async fn create_store(
        &self,
        object: &VectorStoreObject,
        identity: &str,
        attachments: &[PreparedAttachment],
    ) -> Result<(), FileSearchError> {
        let mut encoded = Vec::with_capacity(attachments.len());
        let mut total_bytes = 0;
        for attachment in attachments {
            let chunks = serialize_chunks(&attachment.chunks).await?;
            total_bytes += chunks.1;
            validate_capacity(total_bytes, 0)?;
            encoded.push(chunks);
        }
        let mut tx = self.pool.begin().await?;
        model::insert_store(&mut tx, object, identity).await?;
        for (attachment, (chunks, storage_bytes)) in attachments.iter().zip(encoded) {
            model::publish_attachment(&mut tx, &object.id, identity, attachment, &chunks, storage_bytes).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn attach(
        &self,
        store_id: &str,
        identity: &str,
        attachment: &PreparedAttachment,
    ) -> Result<(), FileSearchError> {
        let (chunks, storage_bytes) = serialize_chunks(&attachment.chunks).await?;
        let mut tx = self.pool.begin().await?;
        model::publish_attachment(&mut tx, store_id, identity, attachment, &chunks, storage_bytes).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn attachment(
        &self,
        store_id: &str,
        file_id: &str,
    ) -> Result<Option<VectorStoreFileObject>, FileSearchError> {
        let data = model::get_attachment_data(&self.pool, store_id, file_id).await?;
        data.as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(Into::into)
    }

    /// Keyset pagination orders ties by ID and never fetches uploaded bytes.
    pub(crate) async fn list<T: DeserializeOwned>(
        &self,
        collection: Collection,
        store_id: Option<&str>,
        params: &ListParams,
    ) -> Result<Vec<T>, FileSearchError> {
        // Stores are scoped by `store_id` and files by `purpose`; a listing never
        // carries both, so they share one bind slot and one column name.
        let scope = if let Some(store_id) = store_id {
            Some(("store_id", store_id))
        } else if matches!(collection, Collection::Files) {
            params.purpose.as_deref().map(|purpose| ("purpose", purpose))
        } else {
            None
        };
        let rows = model::list_collection_data(&self.pool, collection, scope, params).await?;
        rows.iter()
            .map(|row| serde_json::from_str(row).map_err(Into::into))
            .collect()
    }

    /// Returns one keyset page with current aggregate counts, using one
    /// attachment query for the page instead of one query per store.
    pub(crate) async fn list_stores(&self, params: &ListParams) -> Result<Vec<VectorStoreObject>, FileSearchError> {
        let stores: Vec<VectorStoreObject> = self.list(Collection::Stores, None, params).await?;
        let ids: Vec<&str> = stores.iter().map(|store| store.id.as_str()).collect();
        let mut current = lifecycle::store_objects(&self.pool, &ids).await?;
        Ok(stores
            .into_iter()
            .filter_map(|store| current.remove(&store.id))
            .collect())
    }

    /// Streaming row decoding bounds corpus memory before deserializing vectors.
    /// The repository passes its own admission limit for exact search.
    pub(crate) async fn chunks_with_limit(
        &self,
        store_ids: &[String],
        max_bytes: i64,
    ) -> Result<Vec<RetrievedChunk>, FileSearchError> {
        model::chunks_with_limit(&self.pool, store_ids, max_bytes).await
    }

    pub(crate) async fn visible_chunk_origins(
        &self,
        origins: &[&ChunkOrigin],
        filter: Option<&SearchFilter>,
    ) -> Result<std::collections::HashMap<ChunkOrigin, FileAttributes>, FileSearchError> {
        model::visible_chunk_origins(&self.pool, origins, filter).await
    }
}

fn upload_ownership_expired() -> FileSearchError {
    FileSearchError::Unavailable("Upload ownership expired; retry the upload".into())
}

fn check_upload_row(result: Result<u64, sqlx::Error>) -> Result<(), FileSearchError> {
    match result {
        Ok(1) => Ok(()),
        Ok(_) => Err(upload_ownership_expired()),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn validate_capacity(bytes: i64, chunks: i64) -> Result<(), FileSearchError> {
    validate_capacity_with_limit(bytes, chunks, MAX_CORPUS_BYTES)
}

pub(crate) fn validate_capacity_with_limit(bytes: i64, chunks: i64, max_bytes: i64) -> Result<(), FileSearchError> {
    if bytes > max_bytes || chunks > MAX_CORPUS_CHUNKS {
        return Err(FileSearchError::InvalidRequest(format!(
            "Vector store exceeds {} MiB of serialized chunks or 10000 chunks; reduce file size or use another vector store",
            max_bytes / (1024 * 1024)
        )));
    }
    Ok(())
}

pub(crate) async fn serialize_chunks(chunks: &[StoredChunk]) -> Result<(Vec<String>, i64), FileSearchError> {
    serialize_chunks_with_limit(chunks, MAX_CORPUS_BYTES).await
}

pub(crate) async fn serialize_chunks_with_limit(
    chunks: &[StoredChunk],
    max_bytes: i64,
) -> Result<(Vec<String>, i64), FileSearchError> {
    let mut encoded = Vec::with_capacity(chunks.len());
    let mut bytes = 0i64;
    for (index, chunk) in chunks.iter().enumerate() {
        let data = serde_json::to_string(chunk)?;
        bytes = bytes.saturating_add(i64::try_from(data.len()).unwrap_or(i64::MAX));
        validate_capacity_with_limit(bytes, i64::try_from(index + 1).unwrap_or(i64::MAX), max_bytes)?;
        encoded.push(data);
        // Each chunk is bounded. Yield between small groups so cancellation and
        // other requests remain responsive while preparing a large publication.
        if index % 32 == 0 {
            tokio::task::yield_now().await;
        }
    }
    Ok((encoded, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        storage::create_pool_with_schema,
        tool::file_search::FileSearchService,
        types::file_search::{
            AttachmentStatus, CreateVectorStoreRequest, FileAttributes, FileSearchConfig,
            VectorStoreFileChunkingStrategy,
        },
    };

    async fn prepared(
        service: &FileSearchService,
        store_id: &str,
        count: usize,
        dimensions: usize,
    ) -> PreparedAttachment {
        let file = service
            .upload_file("capacity.txt", "text/plain", "assistants", b"capacity".to_vec())
            .await
            .unwrap();
        PreparedAttachment {
            parsed_content: "test content".into(),
            object: VectorStoreFileObject {
                id: file.id.clone(),
                object: "vector_store.file".into(),
                created_at: 0,
                vector_store_id: store_id.into(),
                status: AttachmentStatus::Completed,
                usage_bytes: 0,
                attributes: FileAttributes::default(),
                chunking_strategy: VectorStoreFileChunkingStrategy::Other,
                last_error: None,
            },
            dimensions: i64::try_from(dimensions).unwrap(),
            chunks: (0..count)
                .map(|chunk_index| StoredChunk {
                    file_id: file.id.clone(),
                    filename: file.filename.clone(),
                    chunk_index,
                    text: "capacity".into(),
                    attributes: FileAttributes::default(),
                    embedding: (dimensions != 0).then(|| vec![std::f64::consts::PI; dimensions]),
                })
                .collect(),
        }
    }

    #[tokio::test]
    async fn large_serialized_embedding_is_published_within_capacity() {
        let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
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
        let store = service
            .create_vector_store(CreateVectorStoreRequest::default())
            .await
            .unwrap();
        let attachment = prepared(&service, &store.id, 512, 4096).await;
        let storage = FileSearchStorage::new(pool);
        storage
            .attach(&store.id, "keyword:cl100k_base:v1", &attachment)
            .await
            .unwrap();
        assert_eq!(
            storage
                .chunks_with_limit(std::slice::from_ref(&store.id), MAX_CORPUS_BYTES)
                .await
                .unwrap()
                .len(),
            512
        );
        assert_eq!(service.get_vector_store(&store.id).await.unwrap().file_counts.total, 1);
    }

    #[tokio::test]
    async fn store_chunk_capacity_is_checked_across_attachments() {
        let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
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
        let store = service
            .create_vector_store(CreateVectorStoreRequest::default())
            .await
            .unwrap();
        let storage = FileSearchStorage::new(pool);
        for _ in 0..5 {
            storage
                .attach(
                    &store.id,
                    "keyword:cl100k_base:v1",
                    &prepared(&service, &store.id, 2000, 0).await,
                )
                .await
                .unwrap();
        }
        let overflow = prepared(&service, &store.id, 1, 0).await;
        assert!(matches!(
            storage.attach(&store.id, "keyword:cl100k_base:v1", &overflow).await,
            Err(FileSearchError::InvalidRequest(_))
        ));
        assert_eq!(
            storage
                .chunks_with_limit(std::slice::from_ref(&store.id), MAX_CORPUS_BYTES)
                .await
                .unwrap()
                .len(),
            10000
        );
        assert_eq!(service.get_vector_store(&store.id).await.unwrap().file_counts.total, 5);
    }

    #[tokio::test]
    async fn store_serialized_capacity_is_checked_across_attachments() {
        let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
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
        let store = service
            .create_vector_store(CreateVectorStoreRequest::default())
            .await
            .unwrap();
        let storage = FileSearchStorage::new(pool);
        let first = prepared(&service, &store.id, 512, 4096).await;
        storage
            .attach(&store.id, "keyword:cl100k_base:v1", &first)
            .await
            .unwrap();
        let overflow = prepared(&service, &store.id, 512, 4096).await;
        assert!(matches!(
            storage.attach(&store.id, "keyword:cl100k_base:v1", &overflow).await,
            Err(FileSearchError::InvalidRequest(_))
        ));
        assert_eq!(
            storage
                .chunks_with_limit(std::slice::from_ref(&store.id), MAX_CORPUS_BYTES)
                .await
                .unwrap()
                .len(),
            512
        );
        assert_eq!(service.get_vector_store(&store.id).await.unwrap().file_counts.total, 1);
        assert!(
            storage
                .attachment(&store.id, &overflow.object.id)
                .await
                .unwrap()
                .is_none()
        );
    }
}
