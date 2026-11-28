//! Adapt Messages connector declarations to protocol-neutral tools.
use crate::tool::ToolError;
use crate::types::messages::ToolParam;
use crate::types::messages::mcp::MessagesMcpToolset;
use crate::types::messages::parameters::McpServer;
use crate::types::tools::{McpApprovalMode, McpApprovalPolicy, McpToolFilter, McpToolParam};
use std::collections::HashSet;

/// Validate the locally executed connector's paired servers and toolsets.
///
/// # Errors
/// Rejects ambiguous server identities and missing or duplicate toolsets before I/O.
pub(crate) fn validate_connector(servers: &[McpServer], tools: &[ToolParam]) -> Result<(), ToolError> {
    let mut names = HashSet::new();
    for server in servers {
        let config = &server.configuration;
        if config.name.is_empty() || !names.insert(config.name.as_str()) {
            return Err(ToolError::Config(
                "MCP server names must be non-empty and unique".to_owned(),
            ));
        }
        if config.kind != "url" {
            return Err(ToolError::Config(
                "Messages MCP connector requires URL servers".to_owned(),
            ));
        }
        if !config.url.starts_with("https://") {
            return Err(ToolError::Config("Messages MCP server URLs must use HTTPS".to_owned()));
        }
        if config.tool_configuration.is_some() {
            return Err(ToolError::Config(
                "Messages MCP connector uses mcp_toolset; move legacy tool_configuration to default_config/configs"
                    .to_owned(),
            ));
        }
    }
    let mut used = HashSet::new();
    for tool in tools.iter().filter_map(|tool| match tool {
        ToolParam::McpToolset(tool) => Some(tool),
        _ => None,
    }) {
        let server = tool.mcp_server_name.as_str();
        if !names.contains(server) {
            return Err(ToolError::Config(
                "mcp_toolset must reference a declared MCP server".to_owned(),
            ));
        }
        if !used.insert(server) {
            return Err(ToolError::Config(
                "each MCP server must have exactly one mcp_toolset".to_owned(),
            ));
        }
    }
    if used.len() != servers.len() {
        return Err(ToolError::Config(
            "each MCP server must have exactly one mcp_toolset".to_owned(),
        ));
    }
    Ok(())
}

/// Resolve one validated toolset in its original declaration position.
pub(crate) fn connector_tool(servers: &[McpServer], tool: &MessagesMcpToolset) -> Result<McpToolParam, ToolError> {
    let server = servers
        .iter()
        .find(|candidate| candidate.configuration.name == tool.mcp_server_name)
        .ok_or_else(|| ToolError::Config("mcp_toolset must reference a declared MCP server".to_owned()))?;
    let config = &server.configuration;
    Ok(McpToolParam {
        server_label: config.name.clone(),
        server_url: Some(config.url.clone()),
        authorization: server.authorization_token.clone(),
        connector_id: None,
        server_description: None,
        unsupported_async: None,
        loaded_tool_names: None,
        headers: None,
        allowed_tools: None,
        require_approval: Some(McpApprovalPolicy::Mode(McpApprovalMode::Never)),
        defer_loading: None,
        discovered_tools: Vec::new(),
        tool_filter: Some(McpToolFilter::from(tool)),
    })
}
