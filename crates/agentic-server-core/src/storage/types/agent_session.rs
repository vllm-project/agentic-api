//! The conversion boundary for each managed-session JSON column.

use crate::storage::models::agent_session_request::AgentSessionRequest;
use crate::types::agent_sessions::events::CreateSessionEvents;

use crate::storage::models::agent_session::{AgentSession, AgentSessionTurn};
use crate::storage::types::StorageError;
use crate::types::agent_sessions::{
    AgentConfiguration, RequiredAction, ReviewMode, SessionEnvironment, SessionItem, SessionResource, SessionTurn,
    SpendControl,
};
use crate::utils::common::{deserialize_from_str, serialize_to_string};

/// The `agent_sessions.required_actions` column.
pub(crate) fn encode_required_actions(actions: &[RequiredAction]) -> Result<String, StorageError> {
    Ok(serialize_to_string(&actions)?)
}

impl TryFrom<AgentSession> for SessionResource {
    type Error = StorageError;
    fn try_from(row: AgentSession) -> Result<Self, Self::Error> {
        let agent: AgentConfiguration = deserialize_from_str(&row.agent_settings).map_err(invalid_session)?;
        if agent.id != row.agent_id {
            return Err(StorageError::Validation(
                "stored session agent identity does not match".into(),
            ));
        }
        Ok(Self {
            id: row.id,
            object: "agent.session".into(),
            created_at: row.created_at,
            last_active_at: row.last_active_at,
            status: row
                .status
                .parse()
                .map_err(|_| StorageError::Validation("invalid stored session status".into()))?,
            agent,
            metadata: deserialize_from_str(&row.metadata).map_err(invalid_session)?,
            required_actions: deserialize_from_str(&row.required_actions).map_err(invalid_session)?,
            error: row.error,
            usage: row
                .usage
                .as_deref()
                .map(deserialize_from_str)
                .transpose()
                .map_err(invalid_session)?,
            expires_after: None,
            environment: SessionEnvironment::None,
            vault_ids: Vec::new(),
            spend_control: SpendControl::default(),
            review: ReviewMode::None,
        })
    }
}

impl TryFrom<(&SessionResource, &str, i64)> for AgentSession {
    type Error = StorageError;
    fn try_from((session, tenant, revision): (&SessionResource, &str, i64)) -> Result<Self, Self::Error> {
        Ok(Self {
            id: session.id.clone(),
            tenant_id: tenant.into(),
            revision,
            deleted: 0,
            created_at: session.created_at,
            last_active_at: session.last_active_at,
            agent_id: session.agent.id.clone(),
            agent_settings: serialize_to_string(&session.agent)?,
            status: session.status.as_str().into(),
            metadata: serialize_to_string(&session.metadata)?,
            required_actions: encode_required_actions(&session.required_actions)?,
            error: session.error.clone(),
            usage: session.usage.as_ref().map(serialize_to_string).transpose()?,
        })
    }
}

impl TryFrom<AgentSessionTurn> for SessionTurn {
    type Error = StorageError;
    fn try_from(row: AgentSessionTurn) -> Result<Self, Self::Error> {
        Ok(Self {
            id: row.id,
            session_id: row.session_id,
            agent_id: row.agent_id,
            object: "agent.session.turn".into(),
            created_at: row.created_at,
            started_at: row.started_at,
            completed_at: row.completed_at,
            status: row
                .status
                .parse()
                .map_err(|_| StorageError::Validation("invalid stored session status".into()))?,
            error: row
                .error
                .as_deref()
                .map(deserialize_from_str)
                .transpose()
                .map_err(invalid_session)?,
            usage: row
                .usage
                .as_deref()
                .map(deserialize_from_str)
                .transpose()
                .map_err(invalid_session)?,
            subagent_id: None,
            prompt_cache_options: None,
        })
    }
}

impl TryFrom<&SessionTurn> for AgentSessionTurn {
    type Error = StorageError;
    fn try_from(turn: &SessionTurn) -> Result<Self, Self::Error> {
        Ok(Self {
            id: turn.id.clone(),
            session_id: turn.session_id.clone(),
            agent_id: turn.agent_id.clone(),
            created_at: turn.created_at,
            started_at: turn.started_at,
            completed_at: turn.completed_at,
            status: turn.status.as_str().into(),
            error: turn.error.as_ref().map(serialize_to_string).transpose()?,
            usage: turn.usage.as_ref().map(serialize_to_string).transpose()?,
            execution_metadata: None,
        })
    }
}

fn invalid_session(_: serde_json::Error) -> StorageError {
    StorageError::Validation("invalid stored agent session".into())
}

/// A session's reference to one item in the existing conversation history.
#[derive(Debug)]
pub struct SessionItemRecord {
    /// Storage occurrence ID, distinct from the public item ID.
    pub id: String,
    /// Position in this turn's output, derived from stored sequence order.
    pub output_index: Option<u32>,
    pub item: SessionItem,
}

#[derive(Debug)]
pub struct PendingSessionRequest {
    pub id: String,
    pub input: CreateSessionEvents,
    /// The request holds only user messages, waiting for the turn's tool results.
    pub held: bool,
    pub cancel_turn_id: Option<String>,
}

impl TryFrom<AgentSessionRequest> for PendingSessionRequest {
    type Error = StorageError;
    fn try_from(row: AgentSessionRequest) -> Result<Self, Self::Error> {
        Ok(Self {
            id: row.id,
            input: row
                .payload
                .as_deref()
                .map(deserialize_from_str)
                .transpose()
                .map_err(StorageError::Serialization)?
                .unwrap_or(CreateSessionEvents { events: Vec::new() }),
            held: row.held != 0,
            cancel_turn_id: row.cancel_turn_id,
        })
    }
}

impl TryFrom<&CreateSessionEvents> for String {
    type Error = StorageError;
    fn try_from(input: &CreateSessionEvents) -> Result<Self, Self::Error> {
        serialize_to_string(input).map_err(StorageError::Serialization)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Admission {
    Accepted,
    Resumed,
    Duplicate,
    Retry,
    Full,
}
