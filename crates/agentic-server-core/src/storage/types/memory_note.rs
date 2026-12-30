//! Typed codec for memory notes in the item table.

use serde::{Deserialize, Serialize};

use crate::storage::models::item::Item;
use crate::storage::{StorageError, StoreResult};
use crate::types::agent_sessions::memory::MemoryNote;
use crate::utils::common::{deserialize_from_str, serialize_to_string};

/// The `items.metadata` column of a note.
#[derive(Serialize, Deserialize)]
struct NoteMetadata {
    updated_at: i64,
}

/// The `data` and `metadata` columns of a note.
pub(crate) fn encode_content(content: &str, updated_at: i64) -> StoreResult<(String, String)> {
    Ok((
        serialize_to_string(&content)?,
        serialize_to_string(&NoteMetadata { updated_at })?,
    ))
}

impl TryFrom<Item> for MemoryNote {
    type Error = StorageError;

    fn try_from(row: Item) -> StoreResult<Self> {
        let (Some(path), Some(revision)) = (row.note_path, row.note_revision) else {
            return Err(StorageError::Validation("expected a memory note".into()));
        };
        let metadata: NoteMetadata = deserialize_from_str(&row.metadata)?;
        Ok(Self {
            id: row.id,
            path,
            content: Some(deserialize_from_str(&row.data)?),
            revision,
            created_at: row.created_at,
            updated_at: metadata.updated_at,
        })
    }
}
