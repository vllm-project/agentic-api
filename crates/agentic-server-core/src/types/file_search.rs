//! Typed contracts for durable files, vector stores, and retrieval.

mod batches;
mod chunking;
mod config;
mod files;
mod filter;
mod id;
mod lifecycle;
pub use batches::{BatchStatus, CreateFileBatchRequest, FileBatchObject};
pub use chunking::{ChunkingStrategy, ContextualChunking, StaticChunking};
pub use config::{FileSearchConfig, PgvectorConfig, PgvectorIndex};
pub use files::{FILE_PURPOSES, FileExpirationAnchor, FileExpiresAfter, FileObject};
pub(crate) use id::cancelled_upload_error;
pub use id::validate_file_id;
pub use lifecycle::{
    AttachmentStatus, NullablePatch, ParsedFileContent, UpdateVectorStoreFileRequest, UpdateVectorStoreRequest,
    VectorStoreExpirationAnchor, VectorStoreExpiresAfter, VectorStoreFileChunkingStrategy, VectorStoreFileContentPage,
    VectorStoreFileErrorCode, VectorStoreStatus,
};

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{error::Error, types::vector_stores::Ranker};

/// Failures retain diagnostic sources without returning provider or database details to callers.
#[derive(Debug, thiserror::Error)]
pub enum FileSearchError {
    #[error("{0}")]
    InvalidRequest(String),
    #[error("{0}")]
    UnsupportedFile(String),
    #[error("{0}")]
    NotFound(String),
    /// A Files API lookup that matches no stored file, as the recorded response reports it.
    #[error("No such File object: {id}")]
    FileNotFound { id: String, param: &'static str },
    /// A Files API request the recorded responses reject: `invalid_request_error`, `code: null`.
    #[error("{message}")]
    FileRejected {
        message: String,
        param: Option<&'static str>,
    },
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Unavailable(String),
    #[error("local file storage {operation} failed")]
    FileStorage {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("local file storage configuration failed: {0}")]
    Configuration(#[source] Box<Error>),
    #[error("file blob store failed")]
    BlobStore(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("file search repository failed")]
    Repository(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("file search storage failed")]
    Storage(#[from] sqlx::Error),
    #[error("stored file search data could not be decoded")]
    Serialization(#[from] serde_json::Error),
    #[error("retrieval model provider request failed")]
    Provider(#[source] reqwest::Error),
    #[error("retrieval model provider returned an invalid response")]
    ProviderProtocol,
    #[error("retrieval model provider returned malformed JSON")]
    ProviderDecode(#[source] serde_json::Error),
    #[error("file search worker failed")]
    Worker(#[from] tokio::task::JoinError),
    #[cfg(feature = "file-search-pdf")]
    #[error("PDF parsing failed")]
    PdfParse(#[source] lopdf::Error),
}

impl FileSearchError {
    #[must_use]
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::InvalidRequest(_) | Self::UnsupportedFile(_) | Self::FileRejected { .. } => 400,
            #[cfg(feature = "file-search-pdf")]
            Self::PdfParse(_) => 400,
            Self::NotFound(_) | Self::FileNotFound { .. } => 404,
            Self::Conflict(_) => 409,
            Self::Unavailable(_) | Self::FileStorage { .. } | Self::BlobStore(_) => 503,
            Self::Provider(_) | Self::ProviderProtocol | Self::ProviderDecode(_) => 502,
            Self::Storage(_)
            | Self::Serialization(_)
            | Self::Worker(_)
            | Self::Configuration(_)
            | Self::Repository(_) => 500,
        }
    }

    #[must_use]
    pub fn public_message(&self) -> String {
        match self {
            Self::InvalidRequest(message)
            | Self::UnsupportedFile(message)
            | Self::NotFound(message)
            | Self::Conflict(message)
            | Self::Unavailable(message) => message.clone(),
            Self::FileNotFound { id, .. } => format!("No such File object: {id}"),
            Self::FileRejected { message, .. } => message.clone(),
            Self::Provider(_) | Self::ProviderProtocol | Self::ProviderDecode(_) => {
                "Retrieval model service request failed".into()
            }
            Self::Storage(_) | Self::Serialization(_) | Self::Worker(_) => "File search operation failed".into(),
            Self::FileStorage { .. } => {
                "Local file storage is unavailable; check the configured directory, permissions, and file integrity"
                    .into()
            }
            Self::BlobStore(_) => "File storage is unavailable".into(),
            Self::Repository(_) => "File search operation failed".into(),
            Self::Configuration(_) => "Local file storage configuration is invalid".into(),
            #[cfg(feature = "file-search-pdf")]
            Self::PdfParse(_) => "PDF text extraction failed; upload a valid unencrypted PDF containing text".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum AttributeValue {
    String(String),
    Number(f64),
    Boolean(bool),
}

pub type FileAttributes = BTreeMap<String, AttributeValue>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum FilterValue {
    Scalar(AttributeValue),
    List(Vec<AttributeValue>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum ComparisonOperator {
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
    In,
    Nin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum CompoundOperator {
    And,
    Or,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum SearchFilter {
    Comparison(ComparisonFilter),
    Compound(CompoundFilter),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ComparisonFilter {
    #[serde(rename = "type")]
    pub operator: ComparisonOperator,
    pub key: String,
    pub value: FilterValue,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CompoundFilter {
    #[serde(rename = "type")]
    pub operator: CompoundOperator,
    #[cfg_attr(feature = "openapi", schema(no_recursion))]
    pub filters: Vec<SearchFilter>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RankingOptions {
    pub ranker: Option<Ranker>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub score_threshold: Option<f64>,
    pub hybrid_search: Option<HybridSearchOptions>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HybridSearchOptions {
    pub embedding_weight: Option<f64>,
    pub text_weight: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum SearchMode {
    #[serde(alias = "vector")]
    Semantic,
    Keyword,
    Hybrid,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum SearchQuery {
    Text(String),
    Texts(Vec<String>),
}

impl Default for SearchQuery {
    fn default() -> Self {
        Self::Texts(Vec::new())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SearchRequest {
    pub query: SearchQuery,
    pub max_num_results: Option<usize>,
    pub filters: Option<SearchFilter>,
    pub ranking_options: Option<RankingOptions>,
    pub search_mode: Option<SearchMode>,
    #[serde(default)]
    pub rewrite_query: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SearchResponse {
    pub object: String,
    pub search_query: Vec<String>,
    pub data: Vec<SearchResult>,
    pub has_more: bool,
    pub next_page: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SearchResult {
    pub file_id: String,
    pub filename: String,
    pub score: f64,
    pub attributes: FileAttributes,
    pub content: Vec<SearchContent>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SearchContent {
    #[serde(rename = "type")]
    pub type_: String,
    pub text: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CreateVectorStoreRequest {
    pub name: Option<String>,
    pub description: Option<String>,
    pub expires_after: Option<VectorStoreExpiresAfter>,
    #[serde(default)]
    pub file_ids: Vec<String>,
    #[serde(default, deserialize_with = "lifecycle::null_default")]
    #[cfg_attr(feature = "openapi", schema(nullable = true))]
    pub metadata: BTreeMap<String, String>,
    pub chunking_strategy: Option<ChunkingStrategy>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AttachFileRequest {
    pub file_id: String,
    #[serde(default, deserialize_with = "lifecycle::null_default")]
    #[cfg_attr(feature = "openapi", schema(nullable = true))]
    pub attributes: FileAttributes,
    pub chunking_strategy: Option<ChunkingStrategy>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FileCounts {
    pub in_progress: i64,
    pub completed: i64,
    pub failed: i64,
    pub cancelled: i64,
    pub total: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct VectorStoreObject {
    pub id: String,
    pub object: String,
    pub created_at: i64,
    pub name: String,
    pub description: Option<String>,
    pub usage_bytes: i64,
    pub file_counts: FileCounts,
    pub status: VectorStoreStatus,
    pub metadata: Option<BTreeMap<String, String>>,
    pub last_active_at: Option<i64>,
    pub expires_after: Option<VectorStoreExpiresAfter>,
    pub expires_at: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct VectorStoreFileObject {
    pub id: String,
    pub object: String,
    pub created_at: i64,
    pub vector_store_id: String,
    pub status: AttachmentStatus,
    pub usage_bytes: i64,
    pub attributes: FileAttributes,
    pub chunking_strategy: VectorStoreFileChunkingStrategy,
    pub last_error: Option<VectorStoreFileError>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct VectorStoreFileError {
    pub code: VectorStoreFileErrorCode,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct DeleteObject {
    pub id: String,
    pub object: String,
    pub deleted: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ListResponse<T> {
    pub object: String,
    pub data: Vec<T>,
    pub first_id: Option<String>,
    pub last_id: Option<String>,
    pub has_more: bool,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum ListOrder {
    Asc,
    #[default]
    Desc,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ListParams {
    pub filter: Option<AttachmentStatus>,
    pub limit: Option<usize>,
    pub after: Option<String>,
    pub before: Option<String>,
    pub order: Option<ListOrder>,
    pub purpose: Option<String>,
}

impl SearchRequest {
    /// Validates query, ranking, and filter bounds before retrieval or inference.
    ///
    /// # Errors
    /// Returns an invalid-request error for unsupported options or exceeded limits.
    pub fn validate(&self) -> Result<(), FileSearchError> {
        self.validate_with_limit(50)
    }

    pub(crate) fn validate_candidates(&self) -> Result<(), FileSearchError> {
        self.validate_with_limit(if self.uses_model_ranker() { 1_000 } else { 50 })
    }

    pub(crate) fn uses_model_ranker(&self) -> bool {
        self.ranking_options
            .as_ref()
            .and_then(|options| options.ranker)
            .is_some_and(Ranker::uses_model)
    }

    fn validate_with_limit(&self, max_results: usize) -> Result<(), FileSearchError> {
        let queries = match &self.query {
            SearchQuery::Text(query) => std::slice::from_ref(query),
            SearchQuery::Texts(queries) => queries,
        };
        if queries.is_empty()
            || queries.len() > 16
            || queries
                .iter()
                .any(|query| query.trim().is_empty() || query.len() > 4096)
        {
            return invalid("query must contain 1 to 16 nonempty strings of at most 4096 bytes each");
        }
        if !(1..=max_results).contains(&self.max_num_results.unwrap_or(10)) {
            return invalid(&format!("max_num_results must be between 1 and {max_results}"));
        }
        if let Some(options) = &self.ranking_options {
            options.validate()?;
        }
        if let Some(filter) = &self.filters {
            filter.validate_at(0, &mut 0)?;
        }
        Ok(())
    }
}

impl RankingOptions {
    /// # Errors
    /// Returns an invalid-request error for unsupported ranking or invalid weights.
    pub fn validate(&self) -> Result<(), FileSearchError> {
        if let Some(model) = &self.model {
            if model.trim().is_empty() || model.len() > 385 {
                return invalid("ranker model selector must contain 1 to 385 bytes");
            }
            if self.ranker == Some(Ranker::None) {
                return invalid("model selector requires a model ranker");
            }
        }
        if self
            .score_threshold
            .is_some_and(|value| !value.is_finite() || !(0.0..=1.0).contains(&value))
        {
            return invalid("score_threshold must be between 0 and 1");
        }
        if let Some(weights) = &self.hybrid_search {
            let embedding = weights.embedding_weight.unwrap_or(1.0);
            let text = weights.text_weight.unwrap_or(1.0);
            if !embedding.is_finite()
                || !text.is_finite()
                || embedding < 0.0
                || text < 0.0
                || !((embedding + text).is_finite())
                || embedding + text == 0.0
            {
                return invalid("hybrid weights must be finite and nonnegative, with a positive sum");
            }
        }
        Ok(())
    }
}

pub(crate) fn invalid<T>(message: &str) -> Result<T, FileSearchError> {
    Err(FileSearchError::InvalidRequest(message.into()))
}

fn valid_attribute_key(key: &str) -> bool {
    !key.is_empty() && key.chars().take(65).count() <= 64
}

pub(crate) fn validate_attributes(attributes: &FileAttributes) -> Result<(), FileSearchError> {
    if attributes.len() > 16 {
        return invalid("attributes accepts at most 16 keys");
    }
    for (key, value) in attributes {
        if !valid_attribute_key(key) {
            return invalid("attribute keys must contain 1 to 64 characters");
        }
        validate_attribute_value(value)?;
    }
    Ok(())
}

fn validate_attribute_value(value: &AttributeValue) -> Result<(), FileSearchError> {
    match value {
        AttributeValue::String(value) if value.chars().take(513).count() > 512 => {
            invalid("attribute values must not exceed 512 characters")
        }
        AttributeValue::Number(value) if !value.is_finite() => invalid("attribute numbers must be finite"),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod attribute_limit_tests {
    use super::{AttributeValue, SearchRequest, validate_attributes};

    #[test]
    fn attributes_and_filters_measure_unicode_scalar_values() {
        for glyph in ["a", "界", "😀"] {
            for (key_length, value_length, valid) in [(64, 512, true), (65, 512, false), (64, 513, false)] {
                let key = glyph.repeat(key_length);
                let value = glyph.repeat(value_length);
                let attributes = [(key.clone(), AttributeValue::String(value.clone()))].into();
                assert_eq!(validate_attributes(&attributes).is_ok(), valid);
                for (operator, filter_value) in [("eq", serde_json::json!(value)), ("in", serde_json::json!([value]))] {
                    let request: SearchRequest = serde_json::from_value(serde_json::json!({
                        "query": "policy",
                        "filters": {"type": operator, "key": key, "value": filter_value}
                    }))
                    .unwrap();
                    assert_eq!(request.validate().is_ok(), valid);
                }
            }
        }
    }
}
