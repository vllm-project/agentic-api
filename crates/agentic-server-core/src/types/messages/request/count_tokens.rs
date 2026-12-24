//! Typed admission of fields shared with token counting. Provider-only requests keep their raw proxy contract.

use serde::Deserialize;

use super::{MessageParam, SystemPrompt, ToolParam};
use crate::types::messages::parameters::{McpServer, RequestField};

/// Local token counting validates the conversation without generation-only requirements.
/// MCP servers are admitted separately only when a local toolset owns them; legacy configuration stays opaque.
#[derive(Deserialize)]
pub(crate) struct MessagesCountTokensRequest {
    pub(crate) model: String,
    pub(crate) messages: Vec<MessageParam>,
    #[serde(default)]
    pub(crate) system: RequestField<SystemPrompt>,
    #[serde(default)]
    pub(crate) tools: RequestField<Vec<ToolParam>>,
    /// Only a local toolset admits servers; legacy provider configuration stays in the raw projection.
    #[serde(skip)]
    pub(crate) mcp_servers: Option<Vec<McpServer>>,
}
