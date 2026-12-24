//! The built-in tools the gateway knows by name.
//!
//! A built-in tool has a wire type, the `type` tag of its declaration and of an `allowed_tools` entry, and a
//! model-visible name, the function the model calls; the name is also the tool's registry key and, on
//! `/v1/messages`, its gateway executor key. The two strings are equal for every built-in tool today, but they are
//! different contracts, so each has its own mapping. Some wire types have aliases: an `allowed_tools` entry may name
//! web search as `web_search_preview`.

/// A built-in tool the gateway can declare to the model.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltInTool {
    /// The gateway-executed web search tool.
    WebSearch,
    /// The gateway-executed page fetch tool, declared only through `/v1/messages`.
    WebFetch,
    /// The gateway-executed file search tool.
    FileSearch,
    /// The function the model calls to search the deferred tool catalog.
    ToolSearch,
    /// The client-executed local shell tool.
    Shell,
    /// The gateway-executed code interpreter.
    CodeInterpreter,
    /// The client-executed computer tool.
    Computer,
}

impl BuiltInTool {
    /// The `type` tag of the tool's declaration and of an `allowed_tools` entry naming it.
    #[must_use]
    pub const fn wire_type(self) -> &'static str {
        match self {
            Self::WebSearch => "web_search",
            Self::WebFetch => "web_fetch",
            Self::FileSearch => "file_search",
            Self::ToolSearch => "tool_search",
            Self::Shell => "shell",
            Self::CodeInterpreter => "code_interpreter",
            Self::Computer => "computer",
        }
    }

    /// The name of the function the model calls for this tool.
    #[must_use]
    pub const fn model_visible_name(self) -> &'static str {
        match self {
            Self::WebSearch => "web_search",
            Self::WebFetch => "web_fetch",
            Self::FileSearch => "file_search",
            Self::ToolSearch => "tool_search",
            Self::Shell => "shell",
            Self::CodeInterpreter => "code_interpreter",
            Self::Computer => "computer",
        }
    }
}

/// The gateway-executed web search tool.
pub(crate) const WEB_SEARCH_TOOL_NAME: &str = BuiltInTool::WebSearch.model_visible_name();

/// The gateway-executed page fetch tool, declared only through `/v1/messages`.
pub(crate) const WEB_FETCH_TOOL_NAME: &str = BuiltInTool::WebFetch.model_visible_name();

/// The gateway-executed file search tool.
pub(crate) const FILE_SEARCH_TOOL_NAME: &str = BuiltInTool::FileSearch.model_visible_name();

/// The function the model calls to search the deferred tool catalog.
pub(crate) const TOOL_SEARCH_NAME: &str = BuiltInTool::ToolSearch.model_visible_name();

/// The client-executed local shell tool.
pub(crate) const SHELL_FUNCTION_NAME: &str = BuiltInTool::Shell.model_visible_name();

/// The client-executed computer tool.
pub(crate) const COMPUTER_FUNCTION_NAME: &str = BuiltInTool::Computer.model_visible_name();

/// The gateway-executed code interpreter.
pub(crate) const CODE_INTERPRETER_FUNCTION_NAME: &str = BuiltInTool::CodeInterpreter.model_visible_name();
