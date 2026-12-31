//! Agents tool declarations lower into the existing Responses tool registry.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;

use super::history::tool::HistoryOperation;
use super::memory::tool::MemoryOperation;
use super::requests::SessionRequestError;
use crate::types::tools::{
    DomainFilters, FunctionToolParam, McpApprovalMode, McpApprovalPolicy, McpResultFormat, McpToolParam, ResponsesTool,
    ToolSearchExecution, ToolSearchToolParam, WebSearchContextSize, WebSearchToolParam, WebSearchUserLocation,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentTool {
    Function(FunctionToolParam),
    WebSearch(AgentWebSearch),
    Mcp(AgentMcp),
    ToolSearch,
    History(AgentHistory),
    Memory(AgentMemory),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AgentHistory {
    /// Attach an existing store in this project. Omit to create a store when the session is saved.
    pub store_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AgentMemory {
    /// Attach an existing store in this project. Omit to create a store when the session is saved.
    pub store_id: Option<String>,
    /// `OpenAI` returns the store ID under this name too, so a returned declaration can be sent back.
    pub memory_store_id: Option<String>,
    /// When to read and write notes. The model gets this after the agent's own instructions.
    pub instructions: Option<String>,
}

impl AgentMemory {
    /// Default behavior from the Agents memory guide; custom instructions replace this guidance.
    const DEFAULT_INSTRUCTIONS: &str = "Consult relevant saved notes when they can help answer the user. \
        Save or update useful information for future sessions. Read an existing note before changing it.";
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum WebSearchMode {
    Disabled,
    Cached,
    #[default]
    Live,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AgentWebSearch {
    #[serde(default)]
    pub mode: WebSearchMode,
    #[serde(default = "medium_context")]
    pub context_size: WebSearchContextSize,
    pub allowed_domains: Option<Vec<String>>,
    pub location: Option<AgentLocation>,
}

fn medium_context() -> WebSearchContextSize {
    WebSearchContextSize::Medium
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AgentLocation {
    pub city: Option<String>,
    pub country: Option<String>,
    pub region: Option<String>,
    pub timezone: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AgentMcp {
    pub server_label: String,
    pub credential_id: Option<String>,
    pub transport: AgentMcpTransport,
    #[serde(default)]
    pub request_metadata: Map<String, Value>,
    pub allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub connection_origin: McpConnectionOrigin,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum McpConnectionOrigin {
    #[default]
    Service,
    Environment,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentMcpTransport {
    Http {
        server_url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        authorization: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        headers: Option<HashMap<String, String>>,
    },
}

impl AgentTool {
    /// # Errors
    /// Returns an error when the tool requires an unsupported execution capability.
    pub(crate) fn validate(&self, index: usize) -> Result<(), SessionRequestError> {
        if matches!(self, Self::Function(function) if function.description.is_none()) {
            let param = format!("agent.tools[{index}].description");
            return Err(SessionRequestError {
                kind: "invalid_request_error".into(),
                code: Some("missing_required_parameter".into()),
                message: format!("Missing required parameter: '{param}'."),
                param: Some(param),
            });
        }
        let unsupported = match self {
            Self::Function(function) if function.async_execution == Some(true) => {
                Some("Asynchronous session functions are not supported yet.")
            }
            Self::WebSearch(search) if search.mode != WebSearchMode::Live => {
                Some("Session web search currently supports mode='live' only.")
            }
            Self::Mcp(mcp) if mcp.connection_origin != McpConnectionOrigin::Service => {
                Some("MCP connections through a session environment are not supported yet.")
            }
            Self::Mcp(mcp) if mcp.credential_id.is_some() => Some("Session vault credentials are not supported yet."),
            Self::Mcp(mcp) if !mcp.request_metadata.is_empty() => {
                Some("Session MCP request_metadata is not supported yet.")
            }
            Self::Mcp(mcp) if matches!(&mcp.transport, AgentMcpTransport::Http { authorization, headers, .. } if authorization.is_some() || headers.is_some()) => {
                Some("Session MCP inline credentials are not supported yet.")
            }
            _ => None,
        };
        if let Some(message) = unsupported {
            let mut error = SessionRequestError::invalid(message, Some("agent.tools"));
            error.code = Some("unsupported_value".into());
            Err(error)
        } else {
            Ok(())
        }
    }

    #[must_use]
    pub(crate) fn with_defaults(mut self) -> Self {
        if let Self::Function(function) = &mut self {
            function.defer_loading.get_or_insert(false);
            function.async_execution.get_or_insert(false);
        }
        self
    }

    pub(crate) fn validate_all(tools: &[Self]) -> Result<(), SessionRequestError> {
        let history_count = tools.iter().filter(|tool| matches!(tool, Self::History(_))).count();
        if history_count > 1 {
            return Err(SessionRequestError::invalid("duplicate history tool", None));
        }
        let history = history_count == 1;
        let memory = tools.iter().filter(|tool| matches!(tool, Self::Memory(_))).count();
        if memory > 1 {
            return Err(SessionRequestError::invalid("duplicate memory tool", None));
        }
        for (index, tool) in tools.iter().enumerate() {
            tool.validate(index)?;
            let Self::Function(function) = tool else { continue };
            let name = function.name.as_str();
            let owner = if history && HistoryOperation::ALL.iter().any(|op| op.name() == name) {
                "history"
            } else if memory == 1 && MemoryOperation::ALL.iter().any(|op| op.name() == name) {
                "memory"
            } else {
                continue;
            };
            return Err(SessionRequestError::invalid(
                format!("Function name conflicts with {owner}."),
                Some(&format!("agent.tools[{index}].name")),
            ));
        }
        Ok(())
    }

    pub(crate) fn memory(tools: &[Self]) -> Option<&AgentMemory> {
        tools.iter().find_map(|tool| match tool {
            Self::Memory(memory) => Some(memory),
            _ => None,
        })
    }

    /// The agent's instructions, followed by those of its memory tool.
    pub(super) fn instructions(agent: Option<String>, tools: &[Self]) -> Option<String> {
        let Some(memory) = Self::memory(tools).map(|memory| {
            memory
                .instructions
                .as_deref()
                .unwrap_or(AgentMemory::DEFAULT_INSTRUCTIONS)
        }) else {
            return agent;
        };
        Some(match agent {
            Some(mut agent) => {
                agent.push_str("\n\n");
                agent.push_str(memory);
                agent
            }
            None => memory.to_owned(),
        })
    }

    pub(super) fn responses(tools: &[Self]) -> Vec<ResponsesTool> {
        tools.iter().filter_map(Self::single_declaration).collect()
    }

    /// History and memory are admitted separately and normalized through the shared tool declaration path.
    fn single_declaration(&self) -> Option<ResponsesTool> {
        Some(match self {
            Self::History(_) | Self::Memory(_) => return None,
            Self::Function(function) => ResponsesTool::Function(function.clone()),
            Self::ToolSearch => ResponsesTool::ToolSearch(ToolSearchToolParam {
                execution: ToolSearchExecution::Server,
                description: None,
                parameters: None,
                unsupported_async: None,
            }),
            Self::WebSearch(search) => ResponsesTool::WebSearch(WebSearchToolParam {
                search_context_size: Some(search.context_size),
                filters: search.allowed_domains.as_ref().map(|domains| DomainFilters {
                    allowed_domains: Some(domains.clone()),
                    blocked_domains: None,
                }),
                user_location: search.location.as_ref().map(|location| WebSearchUserLocation {
                    type_: Some("approximate".into()),
                    city: location.city.clone(),
                    country: location.country.clone(),
                    region: location.region.clone(),
                    timezone: location.timezone.clone(),
                }),
                ..WebSearchToolParam::default()
            }),
            Self::Mcp(mcp) => {
                let AgentMcpTransport::Http {
                    server_url,
                    authorization,
                    headers,
                } = &mcp.transport;
                ResponsesTool::Mcp(McpToolParam {
                    server_label: mcp.server_label.clone(),
                    server_url: Some(server_url.clone()),
                    authorization: authorization.clone(),
                    headers: headers.clone(),
                    allowed_tools: mcp.allowed_tools.clone(),
                    require_approval: Some(McpApprovalPolicy::Mode(McpApprovalMode::Never)),
                    result_format: McpResultFormat::Structured,
                    ..McpToolParam::default()
                })
            }
        })
    }
}
