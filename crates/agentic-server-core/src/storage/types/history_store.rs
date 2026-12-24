//! Store metadata has one typed codec for create, partial update and retrieval.

use crate::storage::models::history_store::StoreRow;
use crate::storage::{StorageError, StoreResult};
use crate::types::agent_sessions::history::HistoryStore;
use crate::types::conversations::ConversationMetadata;
use crate::utils::common::{deserialize_from_str, serialize_to_string};

pub(crate) fn encode_metadata(metadata: Option<&ConversationMetadata>) -> StoreResult<Option<String>> {
    Ok(metadata.map(serialize_to_string).transpose()?)
}

impl TryFrom<&HistoryStore> for StoreRow {
    type Error = StorageError;

    fn try_from(store: &HistoryStore) -> StoreResult<Self> {
        Ok(Self {
            id: store.id.clone(),
            created_at: store.created_at,
            name: store.name.clone(),
            metadata: encode_metadata(store.metadata.as_ref())?,
        })
    }
}

impl TryFrom<StoreRow> for HistoryStore {
    type Error = StorageError;

    fn try_from(row: StoreRow) -> StoreResult<Self> {
        Ok(Self {
            id: row.id,
            created_at: row.created_at,
            name: row.name,
            metadata: row.metadata.as_deref().map(deserialize_from_str).transpose()?,
        })
    }
}
