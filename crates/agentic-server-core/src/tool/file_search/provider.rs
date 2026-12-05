//! Storage contracts for file search. Implementations own their publication and
//! deletion consistency; the service owns API validation and ingestion.

use futures::future::BoxFuture;
use std::collections::HashMap;
use std::io::Cursor;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::sync::CancellationToken;

use super::ranking::{RankedSearchResult, rank};
use super::service::MAX_BUFFERED_FILE_BYTES;
use crate::storage::file_search::{
    ChunkOrigin, Collection, FilePublicationFailure, FileSearchStorage, MAX_CORPUS_BYTES, PreparedAttachment,
    StoredVectorStore, UploadedFile,
};
use crate::storage::local_files::LocalFiles;
use crate::storage::models::file_search::{self as model, blob_cleanup, lifecycle};
use crate::types::file_search::{
    FileAttributes, FileObject, FileSearchError, ListParams, SearchFilter, SearchMode, SearchRequest,
    UpdateVectorStoreRequest, VectorStoreFileObject, VectorStoreObject, cancelled_upload_error,
};

/// A durable blob store addressed only by generated file IDs. `publish` must
/// create without replacing an existing object, and a successful return means
/// the bytes can be read after a process restart. `remove` is idempotent.
/// Failed or cancelled publication must finish in-flight I/O and remove partial
/// bytes before returning. `remove` must also reclaim staged bytes for the ID
/// after an interrupted process, without scanning unrelated blob keys.
/// Implementations must bound reads by `max_bytes` and check `expected_bytes`.
pub trait FileBlobStore: Send + Sync {
    fn publish<'a>(
        &'a self,
        id: &'a str,
        bytes: &'a [u8],
        cancelled: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), FileSearchError>>;

    fn read<'a>(
        &'a self,
        id: &'a str,
        expected_bytes: i64,
        max_bytes: usize,
    ) -> BoxFuture<'a, Result<Vec<u8>, FileSearchError>>;

    /// Streams a blob with the same durability and cleanup semantics as `publish`.
    /// Providers that only implement buffered publication retain their bounded path.
    fn publish_stream<'a>(
        &'a self,
        id: &'a str,
        reader: &'a mut (dyn AsyncRead + Send + Unpin),
        cancelled: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<usize, FileSearchError>> {
        Box::pin(async move {
            let mut bytes = Vec::new();
            let mut limited = reader.take(MAX_BUFFERED_FILE_BYTES as u64 + 1);
            let len = tokio::select! {
                biased;
                () = cancelled.cancelled() => return Err(cancelled_upload_error()),
                result = limited.read_to_end(&mut bytes) => {
                    result.map_err(|source| FileSearchError::FileStorage { operation: "upload read", source })?
                }
            };
            if len > MAX_BUFFERED_FILE_BYTES {
                return Err(FileSearchError::InvalidRequest(
                    "This blob provider accepts files up to 20 MiB".into(),
                ));
            }
            self.publish(id, &bytes, cancelled).await?;
            Ok(len)
        })
    }

    /// Opens a bounded reader. Providers may override this to avoid buffering the blob.
    fn open_read<'a>(
        &'a self,
        id: &'a str,
        expected_bytes: i64,
        max_bytes: usize,
    ) -> BoxFuture<'a, Result<Box<dyn AsyncRead + Send + Unpin>, FileSearchError>> {
        Box::pin(async move {
            let bytes = self
                .read(id, expected_bytes, max_bytes.min(MAX_BUFFERED_FILE_BYTES))
                .await?;
            Ok(Box::new(Cursor::new(bytes)) as Box<dyn AsyncRead + Send + Unpin>)
        })
    }

    fn remove<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), FileSearchError>>;
}

/// Durable file and vector-store metadata plus a searchable chunk index.
/// Implementations may use one database or compose a metadata database with an
/// external index. `create_store` and `attach` must expose only fully indexed
/// attachments; deletion must remove their searchable chunks. In particular,
/// an external index needs recovery or compensation for cross-system failures.
/// Upload must record durable cleanup intent before publishing bytes. File
/// deletion must record it in the same durable commit that removes metadata.
/// The service clears intent only after metadata is live or bytes are removed.
/// List methods return at most `limit + 1` rows in keyset order; `list_stores`
/// must return current file counts and usage for each row. The service builds
/// the response page and reverses `before` results.
pub trait FileSearchRepository: Send + Sync {
    /// Shared durable metadata and blob-cleanup operations. Providers override
    /// publication, deletion, or search when their index needs extra coordination.
    fn metadata(&self) -> &FileSearchStorage;

    /// Rechecks a ranked origin's attachment generation and current filter values.
    /// Repositories with externally indexed chunks can override the SQL check.
    fn visible_chunk_origins<'a>(
        &'a self,
        origins: &'a [&'a ChunkOrigin],
        filter: Option<&'a SearchFilter>,
    ) -> BoxFuture<'a, Result<HashMap<ChunkOrigin, FileAttributes>, FileSearchError>> {
        Box::pin(self.metadata().visible_chunk_origins(origins, filter))
    }

    /// Stable identity of the chunk index. `None` is reserved for the original
    /// SQL implementation so its existing vector stores remain compatible.
    /// Other implementations return a nonempty name that changes when their
    /// index is replaced with incompatible data.
    fn index_identity(&self) -> Option<&str>;

    /// Whether the portable attachment transaction also publishes this provider's index.
    fn supports_file_batch_ingestion(&self) -> bool {
        self.index_identity().is_none()
    }

    fn upload_file_metadata<'a>(
        &'a self,
        file: &'a FileObject,
        content_type: &'a str,
        owner_token: &'a str,
        cancelled: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), FilePublicationFailure>> {
        Box::pin(FileSearchStorage::upload(
            self.metadata(),
            file,
            content_type,
            owner_token,
            cancelled,
        ))
    }

    fn file<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<UploadedFile, FileSearchError>> {
        Box::pin(FileSearchStorage::file(self.metadata(), id))
    }
    fn file_object<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<FileObject, FileSearchError>> {
        Box::pin(FileSearchStorage::file_object(self.metadata(), id))
    }
    fn store<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<StoredVectorStore, FileSearchError>> {
        Box::pin(FileSearchStorage::store(self.metadata(), id))
    }
    fn store_object<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<VectorStoreObject, FileSearchError>> {
        Box::pin(FileSearchStorage::store_object(self.metadata(), id))
    }

    fn update_store<'a>(
        &'a self,
        id: &'a str,
        request: UpdateVectorStoreRequest,
    ) -> BoxFuture<'a, Result<(), FileSearchError>> {
        Box::pin(lifecycle::update_store(self.metadata().db_pool(), id, request))
    }

    /// Updates the metadata and any index-relevant attributes atomically.
    fn update_attachment<'a>(
        &'a self,
        store_id: &'a str,
        file_id: &'a str,
        attributes: FileAttributes,
    ) -> BoxFuture<'a, Result<VectorStoreFileObject, FileSearchError>> {
        Box::pin(lifecycle::update_attachment(
            self.metadata().db_pool(),
            store_id,
            file_id,
            attributes,
            MAX_CORPUS_BYTES,
        ))
    }

    fn parsed_content<'a>(
        &'a self,
        store_id: &'a str,
        file_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, FileSearchError>> {
        Box::pin(lifecycle::parsed_content(self.metadata().db_pool(), store_id, file_id))
    }

    fn refresh_activity<'a>(&'a self, ids: &'a [String]) -> BoxFuture<'a, Result<(), FileSearchError>> {
        Box::pin(lifecycle::refresh_activity(self.metadata().db_pool(), ids))
    }

    fn due_store_ids(&self, limit: i64) -> BoxFuture<'_, Result<Vec<String>, FileSearchError>> {
        Box::pin(lifecycle::due_store_ids(self.metadata().db_pool(), limit))
    }

    /// Expires a store and deletes its index entries if its deadline is still due.
    fn expire_store<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<bool, FileSearchError>> {
        Box::pin(lifecycle::expire_store(self.metadata().db_pool(), id))
    }

    fn create_store<'a>(
        &'a self,
        object: &'a VectorStoreObject,
        embedding_identity: &'a str,
        attachments: &'a [PreparedAttachment],
    ) -> BoxFuture<'a, Result<(), FileSearchError>>;

    fn attach<'a>(
        &'a self,
        store_id: &'a str,
        embedding_identity: &'a str,
        attachment: &'a PreparedAttachment,
    ) -> BoxFuture<'a, Result<(), FileSearchError>>;

    fn attachment<'a>(
        &'a self,
        store_id: &'a str,
        file_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<VectorStoreFileObject>, FileSearchError>> {
        Box::pin(FileSearchStorage::attachment(self.metadata(), store_id, file_id))
    }

    fn delete<'a>(
        &'a self,
        collection: Collection,
        id: &'a str,
        store_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), FileSearchError>> {
        Box::pin(blob_cleanup::delete_item(
            self.metadata().db_pool(),
            collection,
            id,
            store_id,
        ))
    }

    fn stage_blob_cleanup<'a>(
        &'a self,
        id: &'a str,
        owner_token: &'a str,
        lease_expires_at: i64,
    ) -> BoxFuture<'a, Result<(), FileSearchError>> {
        Box::pin(blob_cleanup::stage(
            self.metadata().db_pool(),
            id,
            owner_token,
            lease_expires_at,
        ))
    }
    fn refresh_blob_cleanup<'a>(
        &'a self,
        id: &'a str,
        owner_token: &'a str,
        lease_expires_at: i64,
    ) -> BoxFuture<'a, Result<bool, FileSearchError>> {
        Box::pin(async move {
            let pool = self.metadata().db_pool();
            Ok(blob_cleanup::refresh_upload_lease(pool, id, owner_token, lease_expires_at).await? != 0)
        })
    }
    fn pending_blob_cleanup<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<String>, FileSearchError>> {
        Box::pin(blob_cleanup::pending(self.metadata().db_pool(), id))
    }
    fn complete_blob_cleanup<'a>(
        &'a self,
        id: &'a str,
        owner_token: &'a str,
    ) -> BoxFuture<'a, Result<(), FileSearchError>> {
        Box::pin(blob_cleanup::complete(self.metadata().db_pool(), id, owner_token))
    }
    fn blob_cleanup_batch(&self, limit: i64, now: i64) -> BoxFuture<'_, Result<Vec<String>, FileSearchError>> {
        Box::pin(blob_cleanup::batch(self.metadata().db_pool(), limit, now))
    }
    fn claim_blob_cleanup<'a>(
        &'a self,
        id: &'a str,
        owner_token: &'a str,
        now: i64,
        lease_expires_at: i64,
    ) -> BoxFuture<'a, Result<bool, FileSearchError>> {
        Box::pin(blob_cleanup::claim(
            self.metadata().db_pool(),
            id,
            owner_token,
            now,
            lease_expires_at,
        ))
    }

    /// Lists immutable file expiration deadlines due for ordinary repository deletion.
    fn expired_file_ids(&self, limit: i64, now: i64) -> BoxFuture<'_, Result<Vec<String>, FileSearchError>> {
        Box::pin(async move { Ok(model::expired_file_ids(self.metadata().db_pool(), limit, now).await?) })
    }

    fn list_files<'a>(&'a self, params: &'a ListParams) -> BoxFuture<'a, Result<Vec<FileObject>, FileSearchError>> {
        Box::pin(FileSearchStorage::list(
            self.metadata(),
            Collection::Files,
            None,
            params,
        ))
    }
    fn list_stores<'a>(
        &'a self,
        params: &'a ListParams,
    ) -> BoxFuture<'a, Result<Vec<VectorStoreObject>, FileSearchError>> {
        Box::pin(FileSearchStorage::list_stores(self.metadata(), params))
    }
    fn list_attachments<'a>(
        &'a self,
        store_id: &'a str,
        params: &'a ListParams,
    ) -> BoxFuture<'a, Result<Vec<VectorStoreFileObject>, FileSearchError>> {
        Box::pin(FileSearchStorage::list(
            self.metadata(),
            Collection::Attachments,
            Some(store_id),
            params,
        ))
    }

    /// Allows an empty semantic store to return without calling embeddings.
    fn has_chunks<'a>(&'a self, store_ids: &'a [String]) -> BoxFuture<'a, Result<bool, FileSearchError>> {
        Box::pin(async move { Ok(model::has_chunks(self.metadata().db_pool(), store_ids).await?) })
    }

    /// Apply filters, ranking, deduplication, threshold, and the global result
    /// limit. Index-backed implementations may retrieve candidates natively.
    fn search<'a>(
        &'a self,
        store_ids: &'a [String],
        queries: &'a [String],
        query_embeddings: &'a [Vec<f64>],
        expected_dimensions: Option<usize>,
        mode: SearchMode,
        request: &'a SearchRequest,
    ) -> BoxFuture<'a, Result<Vec<RankedSearchResult>, FileSearchError>>;
}

impl FileBlobStore for LocalFiles {
    fn publish<'a>(
        &'a self,
        id: &'a str,
        bytes: &'a [u8],
        cancelled: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), FileSearchError>> {
        Box::pin(LocalFiles::publish(self, id, bytes, cancelled))
    }

    fn read<'a>(
        &'a self,
        id: &'a str,
        expected_bytes: i64,
        max_bytes: usize,
    ) -> BoxFuture<'a, Result<Vec<u8>, FileSearchError>> {
        Box::pin(LocalFiles::read(self, id, expected_bytes, max_bytes))
    }

    fn publish_stream<'a>(
        &'a self,
        id: &'a str,
        reader: &'a mut (dyn AsyncRead + Send + Unpin),
        cancelled: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<usize, FileSearchError>> {
        Box::pin(LocalFiles::publish_stream(self, id, reader, cancelled))
    }

    fn open_read<'a>(
        &'a self,
        id: &'a str,
        expected_bytes: i64,
        max_bytes: usize,
    ) -> BoxFuture<'a, Result<Box<dyn AsyncRead + Send + Unpin>, FileSearchError>> {
        Box::pin(async move {
            let file = LocalFiles::open_read(self, id, expected_bytes, max_bytes).await?;
            Ok(Box::new(file) as Box<dyn AsyncRead + Send + Unpin>)
        })
    }

    fn remove<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), FileSearchError>> {
        Box::pin(LocalFiles::remove(self, id))
    }
}

impl FileSearchRepository for FileSearchStorage {
    fn metadata(&self) -> &FileSearchStorage {
        self
    }

    fn index_identity(&self) -> Option<&str> {
        None
    }

    fn create_store<'a>(
        &'a self,
        object: &'a VectorStoreObject,
        embedding_identity: &'a str,
        attachments: &'a [PreparedAttachment],
    ) -> BoxFuture<'a, Result<(), FileSearchError>> {
        Box::pin(FileSearchStorage::create_store(
            self,
            object,
            embedding_identity,
            attachments,
        ))
    }

    fn attach<'a>(
        &'a self,
        store_id: &'a str,
        embedding_identity: &'a str,
        attachment: &'a PreparedAttachment,
    ) -> BoxFuture<'a, Result<(), FileSearchError>> {
        Box::pin(FileSearchStorage::attach(
            self,
            store_id,
            embedding_identity,
            attachment,
        ))
    }

    fn search<'a>(
        &'a self,
        store_ids: &'a [String],
        queries: &'a [String],
        query_embeddings: &'a [Vec<f64>],
        expected_dimensions: Option<usize>,
        mode: SearchMode,
        request: &'a SearchRequest,
    ) -> BoxFuture<'a, Result<Vec<RankedSearchResult>, FileSearchError>> {
        Box::pin(exact_search(
            self,
            store_ids,
            queries,
            query_embeddings,
            request,
            ExactSearchOptions {
                expected_dimensions,
                mode,
                max_bytes: MAX_CORPUS_BYTES,
            },
        ))
    }
}

pub(super) struct ExactSearchOptions {
    pub(super) expected_dimensions: Option<usize>,
    pub(super) mode: SearchMode,
    pub(super) max_bytes: i64,
}

pub(super) async fn exact_search(
    storage: &FileSearchStorage,
    store_ids: &[String],
    queries: &[String],
    query_embeddings: &[Vec<f64>],
    request: &SearchRequest,
    options: ExactSearchOptions,
) -> Result<Vec<RankedSearchResult>, FileSearchError> {
    let chunks = storage.chunks_with_limit(store_ids, options.max_bytes).await?;
    if options.mode != SearchMode::Keyword {
        if !chunks.is_empty() && query_embeddings.len() != queries.len() {
            return Err(FileSearchError::Unavailable(
                "Indexed content changed during search; retry the request".into(),
            ));
        }
        let mut dimension = options.expected_dimensions;
        for chunk in &chunks {
            let vector = chunk.chunk.embedding.as_ref().ok_or_else(|| {
                FileSearchError::Unavailable("Stored embeddings are missing; recreate this vector store".into())
            })?;
            if dimension.is_some_and(|expected| expected != vector.len())
                || vector.is_empty()
                || vector.iter().any(|value| !value.is_finite())
            {
                return Err(FileSearchError::Unavailable(
                    "Stored embeddings are incompatible; recreate this vector store".into(),
                ));
            }
            dimension = Some(vector.len());
        }
    }
    let queries = queries.to_vec();
    let vectors = query_embeddings.to_vec();
    let request = request.clone();
    tokio::task::spawn_blocking(move || rank(chunks, &queries, &vectors, options.mode, &request))
        .await
        .map_err(Into::into)
}
