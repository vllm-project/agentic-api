//! The conversion boundary for each managed-session JSON column.
use crate::types::agent_sessions::SessionSubagent;

use crate::types::agent_sessions::events::CreateSessionEvents;
use crate::types::agent_sessions::tools::AgentTool;

use crate::storage::models::agent_session::{AgentSession, AgentSessionTurn};
use crate::storage::types::StorageError;
use crate::types::agent_sessions::{
    AgentConfiguration, RequiredAction, ReviewMode, SessionEnvironment, SessionItem, SessionResource, SessionTurn,
    SpendControl,
};
use crate::utils::common::{deserialize_from_str, serialize_to_string};

/// Resource kind stored in `agent_sessions`; store records have no session or agent identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentRecordType {
    Session,
    HistoryStore,
    MemoryStore,
}

impl AgentRecordType {
    /// The stored kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::HistoryStore => "history_store",
            Self::MemoryStore => "memory_store",
        }
    }

    /// Store pagination scope. History retains the namespace issued before memory stores were added.
    #[must_use]
    pub const fn cursor_scope(self) -> &'static str {
        match self {
            Self::HistoryStore => "stores",
            Self::Session | Self::MemoryStore => self.as_str(),
        }
    }

    /// The kind as errors name it.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::HistoryStore => "history store",
            Self::MemoryStore => "memory store",
        }
    }

    pub(crate) const fn id_prefix(self) -> &'static str {
        match self {
            Self::Session => "sess_",
            Self::HistoryStore => "histstore_",
            Self::MemoryStore => "memstore_",
        }
    }
}

impl TryFrom<String> for AgentRecordType {
    type Error = StorageError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "session" => Ok(Self::Session),
            "history_store" => Ok(Self::HistoryStore),
            "memory_store" => Ok(Self::MemoryStore),
            _ => Err(StorageError::Validation("invalid stored agent record type".into())),
        }
    }
}

/// The `agent_sessions.required_actions` column.
pub(crate) fn encode_required_actions(actions: &[RequiredAction]) -> Result<String, StorageError> {
    Ok(serialize_to_string(&actions)?)
}

impl TryFrom<AgentSession> for SessionResource {
    type Error = StorageError;
    fn try_from(row: AgentSession) -> Result<Self, Self::Error> {
        if row.record_type != AgentRecordType::Session {
            return Err(StorageError::Validation("expected a session record".into()));
        }
        let agent: AgentConfiguration =
            deserialize_from_str(row.agent_settings.as_deref().ok_or_else(missing_session_field)?)
                .map_err(invalid_session)?;
        if Some(agent.id.as_str()) != row.agent_id.as_deref() {
            return Err(StorageError::Validation(
                "stored session agent identity does not match".into(),
            ));
        }
        Ok(Self {
            id: row.id,
            object: "agent.session".into(),
            created_at: row.created_at,
            last_active_at: row.last_active_at.ok_or_else(missing_session_field)?,
            status: row
                .status
                .as_deref()
                .ok_or_else(missing_session_field)?
                .parse()
                .map_err(|_| StorageError::Validation("invalid stored session status".into()))?,
            agent,
            metadata: deserialize_from_str(&row.metadata).map_err(invalid_session)?,
            required_actions: deserialize_from_str(row.required_actions.as_deref().ok_or_else(missing_session_field)?)
                .map_err(invalid_session)?,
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
            last_active_at: Some(session.last_active_at),
            agent_id: Some(session.agent.id.clone()),
            agent_settings: Some(serialize_to_string(&session.agent)?),
            status: Some(session.status.as_str().into()),
            metadata: serialize_to_string(&session.metadata)?,
            required_actions: Some(encode_required_actions(&session.required_actions)?),
            error: session.error.clone(),
            usage: session.usage.as_ref().map(serialize_to_string).transpose()?,
            record_type: AgentRecordType::Session,
            store_name: None,
            store_members: None,
            active_history_store: session.agent.tools.iter().find_map(|tool| match tool {
                AgentTool::History(history) => history.store_id.clone(),
                _ => None,
            }),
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
            subagent_id: row.subagent_id,
            prompt_cache_options: None,
        })
    }
}

impl TryFrom<&SessionTurn> for AgentSessionTurn {
    type Error = StorageError;
    fn try_from(turn: &SessionTurn) -> Result<Self, Self::Error> {
        Ok(Self {
            id: turn.id.clone(),
            subagent_id: turn.subagent_id.clone(),
            subagent_details: None,
            session_id: turn.session_id.clone(),
            agent_id: turn.agent_id.clone(),
            created_at: turn.created_at,
            started_at: turn.started_at,
            completed_at: turn.completed_at,
            status: turn.status.as_str().into(),
            error: turn.error.as_ref().map(serialize_to_string).transpose()?,
            usage: turn.usage.as_ref().map(serialize_to_string).transpose()?,
            execution_metadata: None,
            checkpoint_seq: None,
        })
    }
}

fn missing_session_field() -> StorageError {
    StorageError::Validation("missing stored session field".into())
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

impl TryFrom<&SessionSubagent> for String {
    type Error = StorageError;
    fn try_from(value: &SessionSubagent) -> Result<Self, Self::Error> {
        Ok(serialize_to_string(value)?)
    }
}

impl TryFrom<&str> for SessionSubagent {
    type Error = StorageError;
    fn try_from(value: &str) -> Result<Self, Self::Error> {
        deserialize_from_str(value).map_err(invalid_session)
    }
}
