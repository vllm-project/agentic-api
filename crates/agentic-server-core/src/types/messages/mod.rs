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
pub mod tool_seam;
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
pub use tool_seam::{
    GATEWAY_TOOL_ALIASES_ENV, GatewayToolMap, UPSTREAM_SERVER_TOOLS_ENV, UpstreamServerTools, adapt_web_search_input,
    call_to_tool_use_block, has_gateway_tool, parse_tool_input, strip_gateway_tool_use, tool_result_block,
    tool_use_to_call,
};
pub use tools::{MessagesNativeTool, MessagesProviderTool, MessagesToolFields};
