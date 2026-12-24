//! The conversion boundary for memory-store rows.

use crate::storage::models::agent_memory_store::AgentMemoryStore;
use crate::storage::types::StorageError;
use crate::types::agent_sessions::stores::StoreResource;
use crate::types::conversations::ConversationMetadata;
use crate::utils::common::{deserialize_from_str, serialize_to_string};

/// The `agent_memory_stores.metadata` column.
pub(crate) fn encode_metadata(metadata: Option<&ConversationMetadata>) -> Result<Option<String>, StorageError> {
    Ok(metadata.map(serialize_to_string).transpose()?)
}

impl TryFrom<AgentMemoryStore> for StoreResource {
    type Error = StorageError;
    fn try_from(row: AgentMemoryStore) -> Result<Self, Self::Error> {
        Ok(Self {
            id: row.id,
            created_at: row.created_at,
            name: row.name,
            metadata: row.metadata.as_deref().map(deserialize_from_str).transpose()?,
        })
    }
}

impl TryFrom<(&StoreResource, &str)> for AgentMemoryStore {
    type Error = StorageError;
    fn try_from((store, tenant): (&StoreResource, &str)) -> Result<Self, Self::Error> {
        Ok(Self {
            id: store.id.clone(),
            tenant_id: tenant.into(),
            created_at: store.created_at,
            name: store.name.clone(),
            metadata: encode_metadata(store.metadata.as_ref())?,
        })
    }
}
