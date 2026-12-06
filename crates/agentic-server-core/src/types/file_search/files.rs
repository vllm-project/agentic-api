//! Typed file upload metadata, expiration policy, and public file objects.

use serde::{Deserialize, Serialize};

/// Upload purposes the Files API accepts, in the order `OpenAI` reports them.
pub const FILE_PURPOSES: [&str; 6] = ["fine-tune", "assistants", "batch", "user_data", "vision", "evals"];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FileObject {
    pub id: String,
    pub object: String,
    pub bytes: i64,
    pub created_at: i64,
    pub filename: String,
    pub purpose: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}

/// The only time anchor supported by Files upload expiration.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum FileExpirationAnchor {
    CreatedAt,
}

/// Requests deletion after a number of seconds from file creation.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FileExpiresAfter {
    pub anchor: FileExpirationAnchor,
    pub seconds: u32,
}
