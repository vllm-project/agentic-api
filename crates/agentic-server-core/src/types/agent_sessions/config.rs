//! Effective agent settings recorded in a managed session.

use serde::{Deserialize, Serialize};

use super::tools::AgentTool;
use super::validation::UnknownFields;
use crate::types::parameters::{ReasoningEffortLevel, ServiceTier};
use crate::types::request_response::ResponseTextConfig;
use crate::utils::common::null_as_default;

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
    /// Accepted for compatibility on input; effective settings always report blocking compaction.
    #[serde(default, rename = "async", deserialize_with = "null_as_default")]
    pub asynchronous: bool,
    #[serde(flatten, skip_serializing)]
    #[cfg_attr(feature = "openapi", schema(ignore))]
    pub extra: UnknownFields,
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
