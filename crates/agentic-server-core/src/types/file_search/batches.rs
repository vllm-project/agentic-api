//! Wire contracts for asynchronous vector store file batches.

use serde::{Deserialize, Serialize};

use super::{AttachFileRequest, ChunkingStrategy, FileAttributes, FileCounts, lifecycle::null_default};

/// A batch supplies either shared options with IDs or independent per-file options.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CreateFileBatchRequest {
    pub file_ids: Option<Vec<String>>,
    pub files: Option<Vec<AttachFileRequest>>,
    #[serde(default, deserialize_with = "null_default")]
    #[cfg_attr(feature = "openapi", schema(nullable = true))]
    pub attributes: FileAttributes,
    pub chunking_strategy: Option<ChunkingStrategy>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum BatchStatus {
    InProgress,
    Completed,
    Cancelled,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FileBatchObject {
    pub id: String,
    pub object: String,
    pub created_at: i64,
    pub vector_store_id: String,
    pub status: BatchStatus,
    pub file_counts: FileCounts,
}
