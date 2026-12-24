use std::collections::HashMap;

use crate::tool::{GatewayBinding, ToolEntry, ToolType};

use super::McpDiscoveredHandler;
use super::handler::McpServerToolSet;
use crate::types::tools::{McpApprovalPolicy, McpToolParam};

/// Registers one tool returned by MCP `tools/list`, keyed by its internal
/// model-visible name while binding its typed discovered-tool parameters to
/// the matching MCP executor. `require_approval` is the declaration's policy.
pub(crate) fn insert_discovered_mcp_entry(
    entries: &mut HashMap<String, ToolEntry>,
    discovered: McpDiscoveredHandler,
    require_approval: Option<&McpApprovalPolicy>,
) {
    let McpDiscoveredHandler { param, handler } = discovered;
    let needs_approval = require_approval.is_some_and(|policy| policy.requires_approval(&param.tool_name));
    let server_label = param.server_label.clone();
    let internal_name = param.internal_name.clone();
    entries.insert(
        internal_name,
        ToolEntry::gateway(
            ToolType::Mcp,
            Some(server_label),
            Some(GatewayBinding::new(handler, param).with_approval(needs_approval)),
        ),
    );
}

/// Apply tool selection before registering executable names or retaining discovery metadata.
pub(crate) fn apply_tool_filter(set: &mut McpServerToolSet, param: &McpToolParam) {
    if let Some(filter) = &param.tool_filter {
        set.discovered_handlers
            .retain(|handler| filter.allows(&handler.param.tool_name));
        set.list_tools_item.tools.retain(|tool| filter.allows(&tool.name));
    }
}
