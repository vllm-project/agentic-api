//! Typed managed-session requests and their provider-established validation rules.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Map;

use super::AgentConfiguration;
use super::config::{AgentCompaction, AgentExperimental, AgentMultiAgent, AgentReasoning};
use super::tools::AgentTool;
use super::validation::{InvalidInputKind, UnknownFields};
use crate::types::io::InputItem;
use crate::types::request_response::{ResponseTextConfig, ResponseTextFormat};
use crate::types::{ReasoningEffortLevel, RequestField, ServiceTier};
use crate::utils::common::uuid7_str;

#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CreateSession {
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<AgentParameters>))]
    pub agent: RequestField<AgentParameters>,
    pub agent_id: Option<String>,
    #[serde(default)]
    pub environment: SessionEnvironmentParameters,
    pub input: Option<SessionInput>,
    pub metadata: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub stream: bool,
    pub stream_options: Option<SessionStreamOptions>,
    #[serde(flatten)]
    #[cfg_attr(feature = "openapi", schema(ignore))]
    pub extra: UnknownFields,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum SessionInput {
    Text(String),
    Messages(Vec<InputItem>),
    Invalid(InvalidInputKind),
}

#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionStreamOptions {
    #[serde(default = "include_obfuscation")]
    pub include_obfuscation: bool,
}

fn include_obfuscation() -> bool {
    true
}

#[derive(Clone, Debug, Default, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentParameters {
    pub model: Option<String>,
    pub instructions: Option<String>,
    pub name: Option<String>,
    pub reasoning: Option<AgentReasoningParameters>,
    pub text: Option<ResponseTextConfig>,
    pub service_tier: Option<ServiceTier>,
    pub tools: Option<Vec<AgentTool>>,
    #[serde(flatten)]
    #[cfg_attr(feature = "openapi", schema(ignore))]
    pub extra: UnknownFields,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentReasoningParameters {
    pub effort: Option<ReasoningEffortLevel>,
    pub summary: Option<String>,
    #[serde(flatten)]
    #[cfg_attr(feature = "openapi", schema(ignore))]
    pub extra: UnknownFields,
}

#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UpdateSession {
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<AgentUpdate>))]
    pub agent: RequestField<AgentUpdate>,
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<BTreeMap<String, String>>))]
    pub metadata: RequestField<BTreeMap<String, String>>,
    #[serde(flatten)]
    #[cfg_attr(feature = "openapi", schema(ignore))]
    pub extra: UnknownFields,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentUpdate {
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    pub model: RequestField<String>,
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<ReasoningUpdate>))]
    pub reasoning: RequestField<ReasoningUpdate>,
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<ServiceTier>))]
    pub service_tier: RequestField<ServiceTier>,
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Vec<AgentTool>>))]
    pub tools: RequestField<Vec<AgentTool>>,
    #[serde(flatten)]
    #[cfg_attr(feature = "openapi", schema(ignore))]
    pub extra: UnknownFields,
}

#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ReasoningUpdate {
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<ReasoningEffortLevel>))]
    pub effort: RequestField<ReasoningEffortLevel>,
    #[serde(flatten)]
    #[cfg_attr(feature = "openapi", schema(ignore))]
    pub extra: UnknownFields,
}

#[derive(Clone, Debug, Serialize, Deserialize, thiserror::Error)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[error("{message}")]
pub struct SessionRequestError {
    #[serde(rename = "type")]
    pub kind: String,
    pub code: String,
    pub message: String,
    pub param: Option<String>,
}

impl SessionRequestError {
    #[must_use]
    pub fn invalid(message: impl Into<String>, param: Option<&str>) -> Self {
        Self {
            kind: "invalid_request_error".into(),
            code: "invalid_request_error".into(),
            message: message.into(),
            param: param.map(str::to_owned),
        }
    }

    /// # Errors
    /// Returns the provider-shaped error for the first unknown member.
    pub fn reject_unknown(extra: &UnknownFields, prefix: &str) -> Result<(), Self> {
        if let Some(name) = extra.0.first() {
            let name = format!("{prefix}{name}");
            let mut error = Self::invalid(format!("Unknown parameter: '{name}'."), Some(&name));
            error.code = "unknown_parameter".into();
            Err(error)
        } else {
            Ok(())
        }
    }

    #[must_use]
    pub fn null_object(param: &str) -> Self {
        let mut error = Self::invalid(
            format!("Invalid type for '{param}': expected an object, but got null instead."),
            Some(param),
        );
        error.code = "invalid_type".into();
        error
    }
}

#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionEnvironmentParameters {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(flatten)]
    #[cfg_attr(feature = "openapi", schema(ignore))]
    pub extra: UnknownFields,
}

impl Default for SessionEnvironmentParameters {
    fn default() -> Self {
        Self {
            kind: "none".into(),
            extra: UnknownFields::default(),
        }
    }
}

impl CreateSession {
    /// # Errors
    /// Returns an error for invalid or unsupported session parameters.
    pub fn validate(&self) -> Result<(), SessionRequestError> {
        SessionRequestError::reject_unknown(&self.extra, "")?;
        SessionRequestError::reject_unknown(&self.environment.extra, "environment.")?;
        match self.environment.kind.as_str() {
            "none" => {}
            "openai_hosted" | "self_hosted" => {
                let mut error = SessionRequestError::invalid(
                    "Session environments are not supported yet; use environment.type='none'.",
                    Some("environment.type"),
                );
                error.code = "unsupported_value".into();
                return Err(error);
            }
            value => {
                let mut error = SessionRequestError::invalid(
                    format!(
                        "Invalid value: '{value}'. Supported values are: 'none', 'openai_hosted', and 'self_hosted'."
                    ),
                    Some("environment.type"),
                );
                error.code = "invalid_value".into();
                return Err(error);
            }
        }
        if let Some(SessionInput::Invalid(kind)) = &self.input {
            let mut error = SessionRequestError::invalid(
                format!(
                    "Invalid type for 'input': expected one of a string or array of objects, but got {} instead.",
                    kind.0
                ),
                Some("input"),
            );
            error.code = "invalid_type".into();
            return Err(error);
        }

        if self.stream_options.is_some() && !self.stream {
            return Err(SessionRequestError::invalid(
                "The 'stream_options' parameter is only allowed when 'stream' is enabled.",
                Some("stream_options"),
            ));
        }
        if self.agent.is_null() {
            return Err(SessionRequestError::null_object("agent"));
        }
        if self.agent_id.is_some() {
            return Err(SessionRequestError::invalid(
                "Saved agents are not implemented by this gateway.",
                Some("agent_id"),
            ));
        }
        let agent = self
            .agent
            .as_ref()
            .ok_or_else(|| SessionRequestError::invalid("agent or agent_id must be provided", None))?;
        SessionRequestError::reject_unknown(&agent.extra, "agent.")?;
        if agent.model.is_none() {
            return Err(SessionRequestError::invalid(
                "agent.model is required when agent_id is omitted",
                None,
            ));
        }
        if let Some(reasoning) = &agent.reasoning {
            SessionRequestError::reject_unknown(&reasoning.extra, "agent.reasoning.")?;
        }
        for (index, tool) in agent.tools.iter().flatten().enumerate() {
            tool.validate(index)?;
        }
        if self.input.is_none() {
            return Err(SessionRequestError::invalid(
                "conversation-only sessions currently require initial input",
                None,
            ));
        }
        Ok(())
    }
}

impl AgentParameters {
    /// # Errors
    /// Returns an error if the inline agent has no model.
    pub fn into_configuration(self) -> Result<AgentConfiguration, SessionRequestError> {
        let model = self
            .model
            .ok_or_else(|| SessionRequestError::invalid("agent.model is required when agent_id is omitted", None))?;
        let reasoning = self.reasoning.unwrap_or_default();
        let mut text = self.text.unwrap_or_default();
        text.format
            .get_or_insert_with(|| ResponseTextFormat::Text { extra: Map::new() });
        text.verbosity.get_or_insert_with(|| "medium".into());
        let tools = self
            .tools
            .unwrap_or_default()
            .into_iter()
            .map(AgentTool::with_defaults)
            .collect();
        Ok(AgentConfiguration {
            id: uuid7_str("agent_"),
            name: self.name,
            model,
            instructions: self.instructions,
            reasoning: AgentReasoning {
                effort: reasoning.effort.unwrap_or(ReasoningEffortLevel::Medium),
                summary: reasoning.summary,
            },
            text,
            service_tier: self.service_tier.unwrap_or(ServiceTier::Auto),
            tools,
            multi_agent: AgentMultiAgent::default(),
            compaction: AgentCompaction::default(),
            experimental: AgentExperimental::default(),
        })
    }
}
