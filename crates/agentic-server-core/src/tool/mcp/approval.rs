//! The approval step of gated MCP tools: where it works, and why an answer cannot be applied.

/// Which requests have an approval step, for the error of a gated tool in those that do not.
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
    /// The approved tool is not among the tools this request can call.
    #[error("The approved MCP tool '{tool_name}' of server '{server_label}' is not available in this request.")]
    ToolUnavailable { server_label: String, tool_name: String },
}
