//! Wire format types for the tool framework.
//!
//! Behavioral logic (registry, handler trait, normalization) lives in [`crate::tool`].

use crate::utils::common::serialize_to_string;
use rmcp::model::CallToolResult;
use serde_json::{Map, Value};
use thiserror::Error;

/// This module contains validated model-call argument types.
pub mod code_interpreter;
/// Domain lists shared by the web tools' declarations.
pub mod domain;
/// The `require_approval` policy of an MCP declaration.
pub mod mcp_approval;
/// The built-in tools the gateway knows by name: their wire types and model-visible names.
pub(crate) mod names;
/// This module contains only serde shapes (serialization/deserialization types).
pub mod params;
/// Tool-search declaration parameters.
pub mod tool_search;
/// Declaration parameters of the Messages-only `web_fetch` tool.
pub mod web_fetch;

pub use code_interpreter::{CodeInterpreterCallArguments, CodeInterpreterCallArgumentsError};
pub use domain::DomainFilters;
pub use mcp_approval::{
    McpApprovalFilter, McpApprovalMode, McpApprovalPolicy, McpApprovalPolicyError, McpApprovalToolFilter,
};
pub use names::BuiltInTool;
pub(crate) use params::McpToolFilter;
pub use params::{
    CodeInterpreterToolParam, CodexNamespaceMember, CodexNamespaceToolParam, ComputerToolParam, CustomToolParam,
    EmptyToolNameError, FileSearchToolParam, FunctionToolParam, LocalShellEnvironment, McpDiscoveredToolParam,
    McpToolParam, NonEmptyToolName, ResponsesTool, ShellEnvironment, ShellToolParam, ToolSearchExecution,
    ToolSearchStatus, ToolSearchToolParam, WebSearchContextSize, WebSearchToolParam, WebSearchUserLocation,
};
pub use web_fetch::WebFetchToolParam;

/// How a gateway MCP call retains its result in canonical history.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum McpResultFormat {
    #[default]
    Text,
    Structured,
}

/// The text the model reads from an MCP tool result: its text parts joined by newlines, else its structured
/// content, else its content, as JSON.
///
/// # Errors
/// Returns a failure to serialize the structured content or content.
pub(crate) fn mcp_result_text(result: &CallToolResult) -> serde_json::Result<String> {
    let mut text = String::new();
    for part in result.content.iter().filter_map(|content| content.as_text()) {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&part.text);
    }
    if !text.is_empty() {
        Ok(text)
    } else if let Some(structured_content) = &result.structured_content {
        serialize_to_string(structured_content)
    } else {
        serialize_to_string(&result.content)
    }
}

#[derive(Debug, Error)]
pub(crate) enum ToolInputError {
    #[error("invalid tool arguments (not a JSON object)")]
    MissingObject,
    #[error("could not parse tool arguments as JSON: {0}")]
    InvalidJson(#[source] serde_json::Error),
    #[error("tool arguments must be a JSON object")]
    NonObject,
}

/// Decode object arguments once, distinguishing malformed JSON from a valid non-object.
pub(crate) fn parse_input(input: &str) -> Result<Map<String, Value>, ToolInputError> {
    match serde_json::from_str(input).map_err(ToolInputError::InvalidJson)? {
        Value::Object(object) => Ok(object),
        _ => Err(ToolInputError::NonObject),
    }
}
