//! Typed managed-session requests and their provider-established validation rules.

use serde::{Deserialize, Serialize};
use serde_json::Map;

use super::config::{AgentCompaction, AgentExperimental, AgentMultiAgent, AgentReasoning};
use super::tools::AgentTool;
use super::validation::{InvalidInputKind, UnknownFields};
use super::{AgentConfiguration, SessionResource};
use crate::types::conversations::{ConversationMetadata, InvalidMetadata};
use crate::types::io::{MultiAgentConfig, ResponsesInput};
use crate::types::request_response::{ReasoningConfig, RequestPayload, ResponseTextConfig, ResponseTextFormat};
use crate::types::{ReasoningEffortLevel, RequestField, ServiceTier};
use crate::utils::common::uuid7_str;

/// Agents Sessions request fields. Inference uses the shared Responses request after typed conversion.
#[derive(Clone, Debug, Default, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentsRequestPayload {
    /// Internal history address for an admitted session turn; never accepted from request JSON.
    #[serde(skip)]
    pub session_id: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<AgentParameters>))]
    pub agent: RequestField<AgentParameters>,
    pub agent_id: Option<String>,
    #[serde(default)]
    pub environment: SessionEnvironmentParameters,
    pub input: Option<SessionInput>,
    /// Custom metadata attached to this session.
    pub metadata: Option<ConversationMetadata>,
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
    Valid(ResponsesInput),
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
    pub compaction: Option<AgentCompaction>,
    pub multi_agent: Option<AgentMultiAgentParameters>,
    #[serde(flatten)]
    #[cfg_attr(feature = "openapi", schema(ignore))]
    pub extra: UnknownFields,
}

/// Creation-only coordination settings. Sessions defaults differ from Responses.
#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentMultiAgentParameters {
    pub enabled: bool,
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<i64>))]
    pub max_concurrent_subagents: RequestField<i64>,
    #[serde(flatten)]
    #[cfg_attr(feature = "openapi", schema(ignore))]
    pub extra: UnknownFields,
}

impl AgentMultiAgentParameters {
    fn effective(&self) -> Result<AgentMultiAgent, SessionRequestError> {
        const PARAM: &str = "agent.multi_agent.max_concurrent_subagents";
        SessionRequestError::reject_unknown(&self.extra, "agent.multi_agent.")?;
        if self.max_concurrent_subagents.is_null() {
            return Err(SessionRequestError::invalid(
                "Omit the concurrency limit instead of passing null",
                Some(PARAM),
            ));
        }
        let limit = self.max_concurrent_subagents.as_ref().copied();
        if let Some(value) = limit
            && !(1..=i64::from(u32::MAX)).contains(&value)
        {
            let (code, description, bound) = if value < 1 {
                ("integer_below_min_value", "below minimum", ">= 1")
            } else {
                ("integer_above_max_value", "above maximum", "<= 4294967295")
            };
            let mut error = SessionRequestError::invalid(
                format!(
                    "Invalid '{PARAM}': integer {description} value. Expected a value {bound}, but got {value} instead."
                ),
                Some(PARAM),
            );
            error.code = Some(code.into());
            return Err(error);
        }
        if !self.enabled && limit.is_some() {
            return Err(SessionRequestError::invalid(
                "agent.multi_agent.max_concurrent_subagents requires multi_agent to be enabled",
                None,
            ));
        }
        Ok(AgentMultiAgent {
            enabled: self.enabled,
            max_concurrent_subagents: self
                .enabled
                .then_some(limit.and_then(|value| u32::try_from(value).ok()).unwrap_or(6)),
        })
    }
}

impl From<&AgentMultiAgent> for AgentMultiAgentParameters {
    fn from(config: &AgentMultiAgent) -> Self {
        Self {
            enabled: config.enabled,
            max_concurrent_subagents: config
                .max_concurrent_subagents
                .map_or(RequestField::Missing, |limit| RequestField::Value(i64::from(limit))),
            extra: UnknownFields::default(),
        }
    }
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
    #[cfg_attr(feature = "openapi", schema(value_type = Option<ConversationMetadata>))]
    pub metadata: RequestField<ConversationMetadata>,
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
    pub code: Option<String>,
    pub message: String,
    pub param: Option<String>,
}

impl SessionRequestError {
    #[must_use]
    pub fn invalid(message: impl Into<String>, param: Option<&str>) -> Self {
        Self {
            kind: "invalid_request_error".into(),
            code: Some("invalid_request_error".into()),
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
            error.code = Some("unknown_parameter".into());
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
        error.code = Some("invalid_type".into());
        error
    }
}

impl From<InvalidMetadata> for SessionRequestError {
    fn from(error: InvalidMetadata) -> Self {
        Self {
            code: Some(error.code().into()),
            ..Self::invalid(error.to_string(), Some(error.param()))
        }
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

impl AgentsRequestPayload {
    /// # Errors
    /// Returns an error for invalid or unsupported session parameters.
    pub fn validate(&self) -> Result<(), SessionRequestError> {
        SessionRequestError::reject_unknown(&self.extra, "")?;
        SessionRequestError::reject_unknown(&self.environment.extra, "environment.")?;
        if let Some(metadata) = &self.metadata {
            metadata.ensure_within_limits()?;
        }
        match self.environment.kind.as_str() {
            "none" => {}
            "openai_hosted" | "self_hosted" => {
                let mut error = SessionRequestError::invalid(
                    "Session environments are not supported yet; use environment.type='none'.",
                    Some("environment.type"),
                );
                error.code = Some("unsupported_value".into());
                return Err(error);
            }
            value => {
                let mut error = SessionRequestError::invalid(
                    format!(
                        "Invalid value: '{value}'. Supported values are: 'none', 'openai_hosted', and 'self_hosted'."
                    ),
                    Some("environment.type"),
                );
                error.code = Some("invalid_value".into());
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
            error.code = Some("invalid_type".into());
            return Err(error);
        }
        if let Some(SessionInput::Valid(input)) = &self.input {
            for (index, item) in input.input_items().enumerate() {
                if item.session_call_type().is_some() {
                    let param = format!("input[{index}].role");
                    let mut error =
                        SessionRequestError::invalid(format!("Missing required parameter: '{param}'."), Some(&param));
                    error.code = Some("missing_required_parameter".into());
                    return Err(error);
                }
            }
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
        if let Some(compaction) = &agent.compaction {
            SessionRequestError::reject_unknown(&compaction.extra, "agent.compaction.")?;
        }
        if let Some(config) = &agent.multi_agent {
            config.effective()?;
        }
        AgentTool::validate_all(agent.tools.as_deref().unwrap_or_default())?;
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
    fn with_defaults(mut self) -> Self {
        let reasoning = self.reasoning.get_or_insert_with(AgentReasoningParameters::default);
        reasoning.effort.get_or_insert(ReasoningEffortLevel::Medium);
        let text = self.text.get_or_insert_with(ResponseTextConfig::default);
        text.format
            .get_or_insert_with(|| ResponseTextFormat::Text { extra: Map::new() });
        text.verbosity.get_or_insert_with(|| "medium".into());
        self.service_tier.get_or_insert(ServiceTier::Auto);
        self.tools = Some(
            self.tools
                .unwrap_or_default()
                .into_iter()
                .map(AgentTool::with_defaults)
                .collect(),
        );
        self
    }

    /// # Errors
    /// Returns an error if the inline agent has no model.
    pub(crate) fn into_configuration(self) -> Result<AgentConfiguration, SessionRequestError> {
        let parameters = self.with_defaults();
        let model = parameters
            .model
            .ok_or_else(|| SessionRequestError::invalid("agent.model is required when agent_id is omitted", None))?;
        let reasoning = parameters.reasoning.unwrap_or_default();
        Ok(AgentConfiguration {
            id: uuid7_str("agent_"),
            name: parameters.name,
            model,
            instructions: parameters.instructions,
            reasoning: AgentReasoning {
                effort: reasoning.effort.unwrap_or(ReasoningEffortLevel::Medium),
                summary: reasoning.summary,
            },
            text: parameters.text.unwrap_or_default(),
            service_tier: parameters.service_tier.unwrap_or(ServiceTier::Auto),
            tools: parameters.tools.unwrap_or_default(),
            multi_agent: parameters
                .multi_agent
                .as_ref()
                .map(AgentMultiAgentParameters::effective)
                .transpose()?
                .unwrap_or_default(),
            compaction: AgentCompaction::default(),
            experimental: AgentExperimental::default(),
        })
    }
}

impl From<&SessionResource> for AgentsRequestPayload {
    fn from(session: &SessionResource) -> Self {
        let agent = &session.agent;
        Self {
            session_id: Some(session.id.clone()),
            agent: RequestField::Value(AgentParameters {
                model: Some(agent.model.clone()),
                instructions: agent.instructions.clone(),
                name: agent.name.clone(),
                reasoning: Some(AgentReasoningParameters {
                    effort: Some(agent.reasoning.effort),
                    summary: agent.reasoning.summary.clone(),
                    ..AgentReasoningParameters::default()
                }),
                text: Some(agent.text.clone()),
                service_tier: Some(agent.service_tier),
                tools: Some(agent.tools.clone()),
                compaction: Some(agent.compaction.clone()),
                multi_agent: Some(AgentMultiAgentParameters::from(&agent.multi_agent)),
                ..AgentParameters::default()
            }),
            // The agent mode loads this round's input from session-owned items during rehydration.
            input: Some(SessionInput::Valid(ResponsesInput::default())),
            ..Self::default()
        }
    }
}

impl TryFrom<AgentsRequestPayload> for RequestPayload {
    type Error = SessionRequestError;

    fn try_from(request: AgentsRequestPayload) -> Result<Self, Self::Error> {
        request.validate()?;
        let agent = request
            .agent
            .into_option()
            .ok_or_else(|| SessionRequestError::invalid("agent or agent_id must be provided", None))?
            .with_defaults();
        let Some(SessionInput::Valid(input)) = request.input else {
            return Err(SessionRequestError::invalid("Invalid initial input.", Some("input")));
        };
        let reasoning = agent.reasoning.unwrap_or_default();
        let multi_agent = agent
            .multi_agent
            .as_ref()
            .map(AgentMultiAgentParameters::effective)
            .transpose()?;
        Ok(Self {
            session_id: request.session_id,
            model: agent.model.ok_or_else(|| {
                SessionRequestError::invalid("agent.model is required when agent_id is omitted", None)
            })?,
            input,
            instructions: AgentTool::instructions(agent.instructions, agent.tools.as_deref().unwrap_or_default()),
            tools: agent.tools.as_deref().map(AgentTool::responses),
            reasoning: Some(Box::new(ReasoningConfig {
                effort: reasoning.effort,
                summary: reasoning.summary,
                context: None,
                generate_summary: None,
                mode: None,
            })),
            text: agent.text.map(Box::new),
            service_tier: agent.service_tier,
            multi_agent: multi_agent.map(|config| MultiAgentConfig {
                enabled: config.enabled,
                max_concurrent_subagents: config.max_concurrent_subagents.map(u64::from),
            }),
            // The shared engine streams inference; the Sessions transport owns the client's stream option.
            stream: true,
            // Session persistence is owned by AgentStore, independently of Responses storage.
            store: false,
            ..Self::default()
        })
    }
}
