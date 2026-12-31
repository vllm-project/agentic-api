//! Sessions coordination items share the history codec with all other input/output items.

use serde::{Deserialize, Serialize};

use super::{AgentAttribution, AgentMessageContent};
use crate::types::io::GatewayCallStatus;

/// A hosted coordination call. Its enclosing item enum supplies the operation's wire discriminator.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentSessionCall<T> {
    pub id: String,
    pub status: GatewayCallStatus,
    #[serde(flatten)]
    pub parameters: T,
    /// Coordinator attribution is internal; Sessions exposes public agent IDs in the call parameters.
    #[serde(skip)]
    pub agent: Option<AgentAttribution>,
}

impl<T> AgentSessionCall<T> {
    #[must_use]
    pub fn new(id: String, status: GatewayCallStatus, parameters: T) -> Self {
        Self {
            id,
            status,
            parameters,
            agent: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CreateSubagent {
    pub agent_id: String,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub content: Vec<AgentMessageContent>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SendSubagentInput {
    pub sender_agent_id: String,
    pub recipient_agent_id: String,
    pub content: Vec<AgentMessageContent>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct WaitForSubagents {
    pub sender_agent_id: String,
    pub recipient_agent_ids: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct InterruptSubagent {
    pub sender_agent_id: String,
    pub recipient_agent_id: String,
}
