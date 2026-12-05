//! The model-visible name of each built-in tool.
//!
//! Each name is also the tool's registry key and, on `/v1/messages`, its gateway executor key. The
//! names are wire values (`function_call.name`, Messages `server_tool_use.name`), so they live here
//! and the tool layer imports them. A declaration's wire type tag can differ: the Responses
//! `web_search_preview` declaration is named `web_search`.

/// The gateway-executed web search tool.
pub(crate) const WEB_SEARCH_TOOL_NAME: &str = "web_search";

/// The gateway-executed page fetch tool, declared only through `/v1/messages`.
pub(crate) const WEB_FETCH_TOOL_NAME: &str = "web_fetch";

/// The gateway-executed file search tool.
pub(crate) const FILE_SEARCH_TOOL_NAME: &str = "file_search";

/// The function the model calls to search the deferred tool catalog.
pub(crate) const TOOL_SEARCH_NAME: &str = "tool_search";

/// The client-executed local shell tool.
pub(crate) const SHELL_FUNCTION_NAME: &str = "shell";

/// The gateway-executed code interpreter.
pub(crate) const CODE_INTERPRETER_FUNCTION_NAME: &str = "code_interpreter";
