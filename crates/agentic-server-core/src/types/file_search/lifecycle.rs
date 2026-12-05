//! Vector-store lifecycle and attachment content wire types.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{FileAttributes, FileSearchError, StaticChunking, invalid};

/// A nullable patch distinguishes an omitted member from explicit JSON null.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(transparent)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct NullablePatch<T>(pub Option<Option<T>>);

impl<T> Default for NullablePatch<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> NullablePatch<T> {
    #[must_use]
    pub const fn is_missing(&self) -> bool {
        self.0.is_none()
    }
}

fn deserialize_patch<'de, D, T>(deserializer: D) -> Result<NullablePatch<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(|value| NullablePatch(Some(value)))
}

pub(super) fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UpdateVectorStoreRequest {
    #[serde(
        default,
        deserialize_with = "deserialize_patch",
        skip_serializing_if = "NullablePatch::is_missing"
    )]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    pub name: NullablePatch<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_patch",
        skip_serializing_if = "NullablePatch::is_missing"
    )]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<BTreeMap<String, String>>))]
    pub metadata: NullablePatch<BTreeMap<String, String>>,
    #[serde(
        default,
        deserialize_with = "deserialize_patch",
        skip_serializing_if = "NullablePatch::is_missing"
    )]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<VectorStoreExpiresAfter>))]
    pub expires_after: NullablePatch<VectorStoreExpiresAfter>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UpdateVectorStoreFileRequest {
    #[serde(deserialize_with = "null_default")]
    #[cfg_attr(feature = "openapi", schema(nullable = true))]
    pub attributes: FileAttributes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum VectorStoreExpirationAnchor {
    LastActiveAt,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct VectorStoreExpiresAfter {
    pub anchor: VectorStoreExpirationAnchor,
    pub days: u16,
}

impl VectorStoreExpiresAfter {
    /// # Errors
    /// Rejects policies outside the supported one to 365 day window.
    pub fn validate(&self) -> Result<(), FileSearchError> {
        if !(1..=365).contains(&self.days) {
            return invalid("expires_after.days must be between 1 and 365");
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum VectorStoreStatus {
    InProgress,
    #[default]
    Completed,
    Expired,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum AttachmentStatus {
    InProgress,
    #[default]
    Completed,
    Cancelled,
    Failed,
}

impl AttachmentStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum VectorStoreFileErrorCode {
    ServerError,
    UnsupportedFile,
    InvalidFile,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct VectorStoreFileContentPage {
    pub object: String,
    pub data: Vec<ParsedFileContent>,
    pub has_more: bool,
    pub next_page: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum ParsedFileContent {
    Text { text: String },
}

/// Resolved chunking parameters for a published attachment.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum VectorStoreFileChunkingStrategy {
    Static {
        #[serde(rename = "static")]
        config: StaticChunking,
    },
    // Legacy rows retained request settings rather than resolved chunk boundaries.
    #[serde(alias = "auto", alias = "contextual")]
    Other,
}
