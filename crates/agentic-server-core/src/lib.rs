// Shared test fixtures import the core by its external crate name.
#[cfg(test)]
extern crate self as agentic_core;

pub mod config;
pub mod error;
pub mod events;
pub mod executor;
pub mod proxy;
pub mod readiness;
pub mod storage;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod tool;
pub mod types;
pub mod upstream_breaker;
pub mod utils;

pub use storage::{
    ConversationData, ConversationStore, DatabaseBackend, DbPool, ItemKind, ResponseData, ResponseMetadata,
    ResponseStore, SchemaManager, StorageError, StoreResult, create_pool, create_pool_with_schema,
};
pub use tool::{
    CodeInterpreterHandler, CodexNamespaceHandler, FunctionHandler, GatewayExecutor, GatewayExecutorRegistration,
    McpServerEntry, ToolEntry, ToolError, ToolHandler, ToolOutput, ToolOutputStatus, ToolRegistry, ToolSearchHandler,
    ToolType, WebSearchHandler,
};
pub use types::{
    AllowedTool, AllowedToolsMode, BuiltInSelector, CodeInterpreterCall, CodeInterpreterCallArguments,
    CodeInterpreterCallArgumentsError, CodeInterpreterCallOutput, CodeInterpreterCallStatus,
    CodeInterpreterCallStreamEvent, CodeInterpreterToolParam, CodexNamespaceMember, CodexNamespaceToolParam,
    CompactRequest, CompactedResponse, CompactionItem, ContextManagement, CustomToolCall, CustomToolCallOutputMessage,
    CustomToolParam, DomainFilters, EmptyToolNameError, FileSearchToolParam, FunctionTool, FunctionToolCall,
    FunctionToolParam, FunctionToolResultMessage, FunctionToolType, GatewayCallStatus, InOutItem, IncompleteDetails,
    InputContent, InputFileContent, InputFunctionToolCall, InputImageContent, InputItem, InputMessage,
    InputMessageContent, InputTextContent, InputTokenDetails, LocalShellEnvironment, McpCall, McpCallStatus,
    McpToolParam, NonEmptyToolName, OpaqueReasoning, OpaqueReasoningError, OutputItem, OutputMessage,
    OutputTextContent, OutputTokenDetails, ReasoningConfig, ReasoningOutput, ReasoningStatus, ReasoningSummaryContent,
    ReasoningSummaryKind, ReasoningTextContent, ReasoningTextKind, RefusalContent, RequestPayload, ResponsePayload,
    ResponseTextConfig, ResponseTextFormat, ResponseUsage, ResponsesInput, ResponsesTool, ShellCall, ShellCallAction,
    ShellCallOutcome, ShellCallOutputContent, ShellCallOutputMessage, ShellCallStatus, ShellEnvironment,
    ShellToolParam, ToolCallOutput, ToolChoice, ToolOutputContent, UnknownAllowedTool, UpstreamRequest, UpstreamTool,
    WebSearchAction, WebSearchActionFindInPage, WebSearchActionOpenPage, WebSearchActionSearch, WebSearchCall,
    WebSearchCallStatus, WebSearchContextSize, WebSearchSource, WebSearchToolParam, WebSearchUserLocation,
};
pub use utils::{utcnow_str, uuid7_str};
