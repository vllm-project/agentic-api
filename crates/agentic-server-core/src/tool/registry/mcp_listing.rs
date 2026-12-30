//! MCP list-tools lifecycle state: which servers this request listed, and what history already holds.

use super::{ToolRegistry, ToolType};
use crate::tool::ToolOwnership;
#[cfg(test)]
use crate::tool::mcp::registry::insert_discovered_mcp_entry;
#[cfg(test)]
use crate::tool::{McpDiscoveredHandler, McpHandler};
use crate::types::io::ResponsesInput;
use crate::types::io::output::McpListTools;
use crate::types::tools::McpDiscoveredToolParam;
#[cfg(test)]
use std::sync::Arc;

impl ToolRegistry {
    /// The discovered MCP parameters on the request's current executable binding.
    pub(crate) fn mcp_tool(&self, tool_name: &str) -> Option<&McpDiscoveredToolParam> {
        match &self.lookup(tool_name)?.ownership {
            ToolOwnership::Gateway(Some(binding)) => binding.mcp_tool(),
            ToolOwnership::Gateway(None) | ToolOwnership::Client => None,
        }
    }

    pub(crate) fn mcp_tools(&self) -> impl Iterator<Item = &McpDiscoveredToolParam> {
        self.entries.keys().filter_map(|name| self.mcp_tool(name))
    }

    /// Resolve an exact server and original tool name against current executable bindings.
    pub(crate) fn mcp_tool_by_identity(&self, server: &str, tool: &str) -> Option<&McpDiscoveredToolParam> {
        self.mcp_tools()
            .find(|params| params.server_label == server && params.tool_name == tool)
    }

    #[cfg(test)]
    pub(crate) fn from_mcp_tools(params: Vec<McpDiscoveredToolParam>) -> Self {
        let mut registry = Self::default();
        for param in params {
            insert_discovered_mcp_entry(
                &mut registry.entries,
                McpDiscoveredHandler {
                    param,
                    handler: Arc::new(McpHandler::discovered_tool_spec_only()),
                },
                None,
            );
        }
        registry
    }

    #[must_use]
    pub fn contains_mcp_server_label(&self, server_label: &str) -> bool {
        self.entries
            .values()
            .any(|entry| entry.tool_type == ToolType::Mcp && entry.server_label.as_deref() == Some(server_label))
    }

    pub(crate) fn cache_listed_mcp_tools(&mut self, input: &ResponsesInput) {
        for list_tools in input.mcp_list_tools() {
            // Only a currently declared MCP server can emit discovery in
            // this request. Ignore history for labels absent from the
            // current registry instead of turning it into a new candidate.
            if let Some(items) = self.mcp_list_tools_items.get_mut(&list_tools.server_label) {
                items.push(list_tools.clone());
            }
        }
    }

    /// Current discovery items without an equivalent successful historical
    /// lifecycle. Failed or changed discovery remains visible to the client
    /// when the request continues (see [`Self::failed_mcp_list_tools`]).
    pub(crate) fn mcp_list_tool_items(&self) -> impl Iterator<Item = &McpListTools> {
        self.mcp_list_tools_items.values().filter_map(|items| {
            let (current, history) = items.split_first()?;
            let already_emitted = current.error.is_none()
                && history
                    .iter()
                    .any(|previous| previous.error.is_none() && previous.tools == current.tools);
            (!already_emitted).then_some(current)
        })
    }

    /// The first declared MCP server whose current tool listing failed and
    /// whose history holds no successful listing. The Responses API does not
    /// list a server again while its listing is in context, so a continuation
    /// keeps going when such a server later fails.
    #[must_use]
    pub(crate) fn failed_mcp_list_tools(&self) -> Option<&McpListTools> {
        self.mcp_list_tools_items.values().find_map(|items| {
            let (current, history) = items.split_first()?;
            (current.error.is_some() && history.iter().all(|previous| previous.error.is_some())).then_some(current)
        })
    }

    /// Marks the current request's discovery lifecycle as consumed.
    pub(crate) fn clear_mcp_list_tool_items(&mut self) {
        self.mcp_list_tools_items.clear();
    }
}
