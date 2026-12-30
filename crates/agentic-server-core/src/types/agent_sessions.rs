//! Managed Agents sessions, distinct from transient Responses continuation sessions.

pub mod config;
pub mod events;
pub mod history;
mod initial;
pub mod items;
pub mod memory;
pub mod message;
#[cfg(feature = "openapi")]
mod openapi;
pub mod requests;
pub mod tools;
mod validation;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

use crate::types::io::AgentMessageContent;
use crate::types::io::ResponseUsage;
use crate::types::request_response::PromptCacheOptions;
use crate::utils::common::{utcnow_str, uuid7_str};
use requests::SessionRequestError;

pub use config::{AgentConfiguration, SessionEnvironment};
pub use events::{SessionEvent, SessionEventData};
pub use items::SessionItem;
pub use requests::{AgentsRequestPayload, SessionInput, UpdateSession};

/// The public identity announced when the coordinator creates a child agent.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionSubagent {
    pub id: String,
    pub object: String,
    pub session_id: String,
    pub name: Option<String>,
    pub instructions: Option<Vec<AgentMessageContent>>,
    pub parent_agent_id: String,
    pub status: SubagentStatus,
    pub opened_at: i64,
    pub closed_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ResponseUsage>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Active,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Idle,
    InProgress,
    RequiresAction,
    Failed,
    BudgetReached,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Queued,
    InProgress,
    Waiting,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionResource {
    pub id: String,
    pub object: String,
    pub created_at: i64,
    pub last_active_at: i64,
    pub expires_after: Option<SessionExpiration>,
    pub status: SessionStatus,
    pub required_actions: Vec<RequiredAction>,
    pub error: Option<String>,
    pub agent: AgentConfiguration,
    pub environment: SessionEnvironment,
    pub metadata: BTreeMap<String, String>,
    pub vault_ids: Vec<String>,
    pub usage: Option<ResponseUsage>,
    pub spend_control: SpendControl,
    pub review: ReviewMode,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ReviewMode {
    None,
    AutoReview,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionExpiration {
    pub anchor: String,
    pub minutes: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SpendControl {
    pub limit: Option<u64>,
    pub consumed: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RequiredAction {
    FunctionCall {
        call_id: String,
        turn_id: String,
        name: String,
        arguments: Map<String, Value>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionTurn {
    pub id: String,
    pub object: String,
    pub session_id: String,
    pub agent_id: String,
    pub subagent_id: Option<String>,
    pub status: TurnStatus,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub completed_at: Option<i64>,
    pub error: Option<TurnError>,
    pub usage: Option<ResponseUsage>,
    pub prompt_cache_options: Option<PromptCacheOptions>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct TurnError {
    pub code: String,
    pub message: String,
}

impl SessionTurn {
    #[must_use]
    pub fn new(session: &SessionResource) -> Self {
        Self {
            id: uuid7_str("turn_"),
            object: "agent.session.turn".into(),
            session_id: session.id.clone(),
            agent_id: session.agent.id.clone(),
            subagent_id: None,
            status: TurnStatus::Queued,
            created_at: utcnow_str(),
            started_at: None,
            completed_at: None,
            error: None,
            usage: None,
            prompt_cache_options: None,
        }
    }
}

impl SessionStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::InProgress => "in_progress",
            Self::RequiresAction => "requires_action",
            Self::Failed => "failed",
            Self::BudgetReached => "budget_reached",
        }
    }
}

impl std::str::FromStr for SessionStatus {
    type Err = SessionRequestError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "idle" => Ok(Self::Idle),
            "in_progress" => Ok(Self::InProgress),
            "requires_action" => Ok(Self::RequiresAction),
            "failed" => Ok(Self::Failed),
            "budget_reached" => Ok(Self::BudgetReached),
            _ => Err(SessionRequestError::invalid("Invalid session status.", None)),
        }
    }
}

impl TurnStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::InProgress => "in_progress",
            Self::Waiting => "waiting",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

impl std::str::FromStr for TurnStatus {
    type Err = SessionRequestError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "queued" => Ok(Self::Queued),
            "in_progress" => Ok(Self::InProgress),
            "waiting" => Ok(Self::Waiting),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(SessionRequestError::invalid("Invalid session status.", None)),
        }
    }
}

/// Address of one admitted session turn. Execution never uses a response or conversation ID to continue it.
#[derive(Clone, Debug)]
pub struct SessionTurnIdentity {
    pub tenant_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub agent_id: String,
}

/// A subagent turn and its public transcript, committed with the root's coordinator checkpoint.
#[derive(Clone, Debug)]
pub struct SubagentTurnOutput {
    pub turn: SessionTurn,
    pub items: Vec<SessionItem>,
}
