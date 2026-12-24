//! The approval step of gated MCP tools: the item that asks for it, and why an answer cannot be applied.

use crate::types::io::{FunctionToolCall, McpApprovalRequest, OutputItem};
use crate::types::tools::McpDiscoveredToolParam;
use crate::utils::uuid7_str;

/// Which requests have an approval step, for the errors of those that do not.
pub(crate) const MCP_APPROVAL_SCOPE: &str = "MCP approval works only in non-streaming, single-agent requests so far";

/// Why a request's `mcp_approval_response` items cannot be applied. The first two are worded as recorded from `OpenAI`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum McpApprovalError {
    #[error("The following MCP approval requests do not have an approval: {}", ids.join(", "))]
    Unanswered { ids: Vec<String> },
    #[error("Duplicate MCP approval response for request ID {id}.")]
    AlreadyAnswered { id: String },
    #[error("No MCP approval request found with id {id}.")]
    UnknownRequest { id: String },
    /// The client sent a stored request back with another server, tool or arguments.
    #[error("MCP approval request {id} does not match the stored request.")]
    RequestMismatch { id: String },
    /// The approved tool is not among the tools this request can call.
    #[error("The approved MCP tool '{tool_name}' of server '{server_label}' is not available in this request.")]
    ToolUnavailable { server_label: String, tool_name: String },
}

/// The public item for a call to a gated tool. Its ID is new, so it never repeats an ID the model server reused.
pub(crate) fn approval_request_item(call: &FunctionToolCall, tool: &McpDiscoveredToolParam) -> OutputItem {
    OutputItem::McpApprovalRequest(McpApprovalRequest {
        agent: call.agent.clone(),
        id: uuid7_str("mcpr_"),
        server_label: tool.server_label.clone(),
        name: tool.tool_name.clone(),
        arguments: call.arguments.clone(),
    })
}
