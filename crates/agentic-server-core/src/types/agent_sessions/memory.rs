//! Memory notes: short files that a memory store keeps under a path.

pub(crate) mod tool;
pub use tool::MemoryAccess;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::requests::SessionRequestError;
use super::validation::UnknownFields;

/// A note of a memory store. Lists leave out the content.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MemoryNote {
    pub id: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    pub revision: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

impl MemoryNote {
    /// `OpenAI` derives the ID from the store and the path, so a path names the same note after a deletion.
    pub(crate) fn id_at(store: &str, path: &str) -> String {
        let digest = Sha256::digest(format!("{store}/{path}"));
        let store = store.split_once('_').map_or(store, |(_, id)| id);
        format!("note_{digest:x}_{store}")
    }

    pub(crate) fn validate_path(path: &str) -> Result<(), SessionRequestError> {
        if path.contains('\0') || path.split('/').any(|part| matches!(part, "" | "." | "..")) {
            return Err(SessionRequestError::invalid(
                "A note needs a relative file path without empty, '.' or '..' components",
                None,
            ));
        }
        Ok(())
    }

    pub(crate) fn validate_revision(revision: i64) -> Result<(), SessionRequestError> {
        if revision < 0 {
            return Err(SessionRequestError::invalid(
                format!(
                    "Invalid 'expected_revision': integer below minimum value. Expected a value >= 0, but got {revision} instead."
                ),
                Some("expected_revision"),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CreateMemoryNote {
    pub path: String,
    pub content: String,
    #[serde(flatten)]
    #[cfg_attr(feature = "openapi", schema(ignore))]
    pub extra: UnknownFields,
}

impl CreateMemoryNote {
    pub(crate) fn validate(&self) -> Result<(), SessionRequestError> {
        SessionRequestError::reject_unknown(&self.extra, "")?;
        MemoryNote::validate_path(&self.path)
    }
}

#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UpdateMemoryNote {
    pub content: String,
    /// The revision this edit is based on. If the note has another one, the answer is 409.
    #[cfg_attr(feature = "openapi", schema(minimum = 0))]
    pub expected_revision: i64,
    #[serde(flatten)]
    #[cfg_attr(feature = "openapi", schema(ignore))]
    pub extra: UnknownFields,
}

impl UpdateMemoryNote {
    pub(crate) fn validate(&self) -> Result<(), SessionRequestError> {
        SessionRequestError::reject_unknown(&self.extra, "")?;
        MemoryNote::validate_revision(self.expected_revision).map_err(|mut error| {
            error.code = Some("integer_below_min_value".into());
            error
        })
    }
}
