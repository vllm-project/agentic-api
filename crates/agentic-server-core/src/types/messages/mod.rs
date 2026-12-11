//! Anthropic Messages API (`/v1/messages`) wire types.
//!
//! The gateway serves `/v1/messages` natively: requests that declare a
//! gateway-owned tool are driven through a Messages-native tool loop that talks
//! to vLLM `/v1/messages` upstream (see `executor::messages_loop`); everything
//! else is a transparent proxy unless `thread` requests local continuation.
//! These Anthropic wire types are shared by the handler, loop, and tool seam.

pub mod content;
pub mod mcp;
pub mod parameters;
pub mod request;
pub mod server_tools;
pub mod thread;
pub(crate) mod tool_call;
pub mod tool_choice;
/// Historical paths for the Messages native tool version tables.
pub mod tool_seam {
    pub use super::tool_result_block;
    pub use super::tools::{
        NATIVE_WEB_FETCH_TYPE, NATIVE_WEB_FETCH_VERSIONS, NATIVE_WEB_SEARCH_TYPE, NATIVE_WEB_SEARCH_VERSIONS,
        NativeToolVersion,
    };
}
pub mod tools;

pub use content::ContentBlock;
pub use request::{
    GatewayToolResult, MessageContent, MessageParam, MessagesRequest, OutputConfig, ReasoningEffort,
    ReasoningEffortLevel, SystemBlock, SystemPrompt, ToolParam, ToolResultBlock, ToolResultContent,
};
pub use server_tools::{
    PlainTextSource, ServerToolResultBlock, ServerToolUseBlock, WebFetchDocument, WebFetchErrorCode, WebFetchResult,
    WebFetchToolResultContent, WebSearchErrorCode, WebSearchResultBlock, WebSearchToolResultContent,
    WebSearchToolResultError,
};
pub use tool_choice::{MessagesToolChoice, MessagesToolChoiceOptions};
pub use tools::{MessagesNativeTool, MessagesProviderTool, MessagesToolFields};

/// Build the tool result fed back to the model after a gateway call.
#[must_use]
pub fn tool_result_block(tool_use_id: &str, output: String, is_error: bool) -> GatewayToolResult {
    GatewayToolResult::new(tool_use_id, output, is_error)
}
