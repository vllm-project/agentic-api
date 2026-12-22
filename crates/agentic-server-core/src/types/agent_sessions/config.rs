//! Effective agent settings recorded in a managed session.

use serde::{Deserialize, Serialize};

use super::tools::AgentTool;
use crate::types::parameters::{ReasoningEffortLevel, ServiceTier};
use crate::types::request_response::{ReasoningConfig, RequestPayload, ResponseTextConfig};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentConfiguration {
    pub id: String,
    pub name: Option<String>,
    pub model: String,
    pub instructions: Option<String>,
    pub reasoning: AgentReasoning,
    pub text: ResponseTextConfig,
    pub service_tier: ServiceTier,
    pub tools: Vec<AgentTool>,
    pub multi_agent: AgentMultiAgent,
    pub compaction: AgentCompaction,
    pub experimental: AgentExperimental,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentReasoning {
    pub effort: ReasoningEffortLevel,
    pub summary: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentMultiAgent {
    pub enabled: bool,
    pub max_concurrent_subagents: Option<u32>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentCompaction {
    #[serde(rename = "async")]
    pub asynchronous: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentExperimental {
    pub time_awareness: bool,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEnvironment {
    #[default]
    None,
}

impl AgentConfiguration {
    /// The existing Responses executor owns inference, tools, and model-facing lowering.
    /// Session history is supplied separately by the session owner.
    #[must_use]
    pub fn request(&self) -> RequestPayload {
        RequestPayload {
            model: self.model.clone(),
            instructions: self.instructions.clone(),
            tools: Some(self.tools.iter().map(AgentTool::responses).collect()),
            reasoning: Some(Box::new(ReasoningConfig {
                effort: Some(self.reasoning.effort),
                summary: self.reasoning.summary.clone(),
                context: None,
                generate_summary: None,
                mode: None,
            })),
            text: Some(Box::new(self.text.clone())),
            service_tier: Some(self.service_tier),
            stream: true,
            store: false,
            ..RequestPayload::default()
        }
    }
}
