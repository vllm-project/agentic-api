//! In-tree ingestion, retrieval, and the Responses file search built-in tool.

mod embeddings;
pub(crate) mod handler;
mod ingest;
mod models;
mod pgvector;
mod provider;
mod ranking;
mod service;
mod sqlite_vec;

pub use crate::storage::file_search::{
    ChunkOrigin, Collection, FilePublicationFailure, FileSearchStorage as SqlFileSearchRepository, PreparedAttachment,
    StoredChunk, StoredFileContent, StoredVectorStore, UploadedFile,
};
pub use crate::storage::local_files::LocalFiles as LocalFileBlobStore;
pub use crate::types::file_search::FileSearchError;
pub use handler::{FileSearchExecutionParams, FileSearchExecutor, FileSearchHandler};
pub use pgvector::PgvectorRepository;
pub use provider::{FileBlobStore, FileSearchRepository};
pub use ranking::{RankedOrigin, RankedSearchResult};
pub use service::{FileDownload, FileSearchRuntime, FileSearchService, FileUpload, MAX_FILE_BYTES};
pub use sqlite_vec::SqliteVecRepository;
