//! Typed codecs for store records in the agent table. Stores do not have session or agent identities.

use std::collections::BTreeSet;

use crate::storage::models::agent_session::AgentSession;
use crate::storage::types::agent_session::AgentRecordType;
use crate::storage::{StorageError, StoreResult};
use crate::types::agent_sessions::history::HistoryStore;
use crate::types::conversations::ConversationMetadata;
use crate::utils::common::{deserialize_from_str, serialize_to_string};

pub(crate) fn encode_metadata(metadata: Option<&ConversationMetadata>) -> StoreResult<Option<String>> {
    Ok(metadata.map(serialize_to_string).transpose()?)
}

pub(crate) fn members(row: &AgentSession) -> StoreResult<BTreeSet<String>> {
    let encoded = row
        .store_members
        .as_deref()
        .ok_or_else(|| StorageError::Validation("missing store membership".into()))?;
    Ok(deserialize_from_str(encoded)?)
}

pub(crate) fn encode_members(members: &BTreeSet<String>) -> StoreResult<String> {
    Ok(serialize_to_string(members)?)
}

impl TryFrom<(AgentRecordType, &HistoryStore, &str)> for AgentSession {
    type Error = StorageError;

    fn try_from((kind, store, tenant): (AgentRecordType, &HistoryStore, &str)) -> StoreResult<Self> {
        // Only sessions enrolled in a history store are members of a store.
        let members = (kind == AgentRecordType::HistoryStore).then(BTreeSet::new);
        Ok(Self {
            id: store.id.clone(),
            tenant_id: tenant.into(),
            created_at: store.created_at,
            revision: 0,
            deleted: 0,
            agent_id: None,
            agent_settings: None,
            last_active_at: None,
            status: None,
            required_actions: None,
            error: None,
            usage: None,
            metadata: serialize_to_string(&store.metadata)?,
            record_type: kind,
            store_name: store.name.clone(),
            store_members: members.as_ref().map(encode_members).transpose()?,
            active_history_store: None,
        })
    }
}

impl TryFrom<AgentSession> for HistoryStore {
    type Error = StorageError;

    fn try_from(row: AgentSession) -> StoreResult<Self> {
        if row.record_type == AgentRecordType::Session {
            return Err(StorageError::Validation("expected a store record".into()));
        }
        Ok(Self {
            id: row.id,
            created_at: row.created_at,
            name: row.store_name,
            metadata: deserialize_from_str(&row.metadata)?,
        })
    }
}
