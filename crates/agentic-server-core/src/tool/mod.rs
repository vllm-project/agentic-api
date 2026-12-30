//! Tool framework — registry, handler trait, and normalization pipeline.
//!
//! Wire format types (`ResponsesTool`, param structs) live in [`crate::types::tools`].
//! This module owns the behavioral layer: routing, handler interface, and normalization.

pub mod async_execution;
pub(crate) mod catalog;
pub mod code_interpreter;
pub mod codex;
pub mod computer;
pub mod custom;
pub mod declaration;
pub(crate) mod domain_policy;
pub mod executors;
pub mod file_search;
pub mod function;
pub mod handler;
pub(crate) mod history;
pub mod mcp;
pub(crate) mod memory;
pub mod messages;
pub mod normalize;
pub mod ownership;
pub mod registry;
pub mod shell;
pub mod tool_search;
pub mod upstream;
pub mod web_fetch;
pub mod web_search;

pub use code_interpreter::CodeInterpreterHandler;
pub use codex::{CodexNamespaceHandler, NamespaceMap, model_visible_namespace_member_name};
pub use computer::ComputerHandler;
pub use custom::CustomHandler;
pub use declaration::{ToolDeclaration, record_discovered_mcp_tools, registry_tools, responses_declarations};
pub use executors::{GatewayExecutorRegistration, GatewayExecutors};
pub use function::FunctionHandler;
pub(crate) use function::{McpDiscoveryState, SelectedNames};
pub use handler::{
    GatewayExecutor, GatewayToolEventPlan, ToolChoiceSelector, ToolError, ToolHandler, ToolOutput, ToolOutputStatus,
};
pub use mcp::{
    McpApprovalError, McpClient, McpClientPool, McpDiscoveredHandler, McpError, McpHandler, McpOperation,
    McpServerEntry,
};
pub use ownership::{GatewayBinding, ToolOwnership};
pub use registry::{GatewayDispatchResult, ToolEntry, ToolRegistry, ToolType};
pub use shell::ShellHandler;
pub(crate) use tool_search::ToolSearchMetadata;
pub use tool_search::{ToolSearchHandler, ToolSearchState};
pub use upstream::UpstreamRequestError;
pub use web_fetch::WebFetchHandler;
pub use web_search::WebSearchHandler;
pub use web_search::searxng::{SEARXNG_BASE_URL_HINT, validate_searxng_base_url};

use crate::types::io::{AllowedTool, ToolChoice};
use crate::types::tools::BuiltInTool;

/// An `allowed_tools` entry naming a shell or code interpreter must match a declared tool, as the Responses API
/// requires; the web search and file search entries have their own checks. The gateway provides no image generation
/// tool, so an `image_generation` entry is not supported.
pub(crate) fn validate_allowed_built_in_tools(
    declarations: Option<&[ToolDeclaration]>,
    choice: &ToolChoice,
) -> Result<(), ToolError> {
    let ToolChoice::AllowedTools { tools, .. } = choice else {
        return Ok(());
    };
    let has_declared = |kind: fn(&ToolDeclaration) -> bool| declarations.is_some_and(|tools| tools.iter().any(kind));
    for tool in tools {
        let declared = match tool {
            AllowedTool::BuiltIn(selector) => match selector.tool() {
                BuiltInTool::Shell => has_declared(|tool| matches!(tool, ToolDeclaration::Shell(_))),
                BuiltInTool::Computer => has_declared(|tool| matches!(tool, ToolDeclaration::Computer(_))),
                BuiltInTool::CodeInterpreter => {
                    has_declared(|tool| matches!(tool, ToolDeclaration::CodeInterpreter(_)))
                }
                BuiltInTool::WebSearch | BuiltInTool::FileSearch | BuiltInTool::WebFetch | BuiltInTool::ToolSearch => {
                    continue;
                }
            },
            AllowedTool::ImageGeneration => {
                return Err(ToolError::Config(
                    "Tool choice 'image_generation' is not supported: the gateway provides no image generation tool."
                        .to_owned(),
                ));
            }
            AllowedTool::Function { .. }
            | AllowedTool::Custom { .. }
            | AllowedTool::Mcp { .. }
            | AllowedTool::Other(_) => {
                continue;
            }
        };
        if !declared {
            return Err(ToolError::ToolChoiceNotFound {
                name: tool.wire_type().to_owned(),
                selector: ToolChoiceSelector::AllowedToolsEntry,
            });
        }
    }
    Ok(())
}

/// Validate a `web_search` `tool_choice` against the effective declarations.
///
/// A client function named `web_search` is a [`ToolDeclaration::Function`], not
/// a built-in, so forcing the `web_search` selector against it would return a
/// client `function_call` instead of running gateway search. Mirrors the
/// `file_search` declaration check and lives here rather than in the already
/// large `web_search` module to stay within the production-line limit.
pub(crate) fn validate_web_search_tool_choice(
    declarations: Option<&[ToolDeclaration]>,
    choice: &ToolChoice,
) -> Result<(), ToolError> {
    let selected = match choice {
        ToolChoice::WebSearch => true,
        ToolChoice::AllowedTools { tools, .. } => tools.iter().any(|tool| tool.selects(BuiltInTool::WebSearch)),
        _ => false,
    };
    if selected
        && !declarations.is_some_and(|tools| tools.iter().any(|tool| matches!(tool, ToolDeclaration::WebSearch(_))))
    {
        return Err(ToolError::Config(
            "web_search tool_choice requires a declared web_search tool".to_owned(),
        ));
    }
    Ok(())
}
