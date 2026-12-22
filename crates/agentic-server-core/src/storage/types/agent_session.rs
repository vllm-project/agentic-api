//! The conversion boundary for each managed-session JSON column.

use crate::storage::models::agent_session_request::AgentSessionRequest;
use crate::types::agent_sessions::events::CreateSessionEvents;

use crate::storage::models::agent_session::{AgentSession, AgentSessionTurn};
use crate::storage::types::StorageError;
use crate::types::agent_sessions::{SessionResource, SessionTurn};
use crate::utils::common::{deserialize_from_str, serialize_to_string};

impl TryFrom<AgentSession> for SessionResource {
    type Error = StorageError;
    fn try_from(row: AgentSession) -> Result<Self, Self::Error> {
        deserialize_from_str(&row.snapshot).map_err(|_| StorageError::Validation("invalid stored agent session".into()))
    }
}

impl TryFrom<&SessionResource> for String {
    type Error = StorageError;
    fn try_from(session: &SessionResource) -> Result<Self, Self::Error> {
        serialize_to_string(session).map_err(StorageError::Serialization)
    }
}

impl TryFrom<AgentSessionTurn> for SessionTurn {
    type Error = StorageError;
    fn try_from(row: AgentSessionTurn) -> Result<Self, Self::Error> {
        deserialize_from_str(&row.snapshot)
            .map_err(|_| StorageError::Validation("invalid stored agent session turn".into()))
    }
}

impl TryFrom<&SessionTurn> for String {
    type Error = StorageError;
    fn try_from(turn: &SessionTurn) -> Result<Self, Self::Error> {
        serialize_to_string(turn).map_err(StorageError::Serialization)
    }
}

/// A session's reference to one item in the existing conversation history.
#[derive(Debug)]
pub struct SessionItemReference {
    pub id: String,
    pub turn_id: String,
    pub failed: bool,
    pub tool_error: Option<String>,
}

#[derive(Debug)]
pub struct PendingSessionRequest {
    pub id: String,
    pub input: CreateSessionEvents,
}

impl TryFrom<AgentSessionRequest> for PendingSessionRequest {
    type Error = StorageError;
    fn try_from(row: AgentSessionRequest) -> Result<Self, Self::Error> {
        Ok(Self {
            id: row.id,
            input: deserialize_from_str(&row.payload).map_err(StorageError::Serialization)?,
        })
    }
}

impl TryFrom<&CreateSessionEvents> for String {
    type Error = StorageError;
    fn try_from(input: &CreateSessionEvents) -> Result<Self, Self::Error> {
        serialize_to_string(input).map_err(StorageError::Serialization)
    }
}
