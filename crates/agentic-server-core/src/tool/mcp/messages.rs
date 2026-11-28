//! Adapt Messages connector declarations to protocol-neutral tools.
use crate::tool::{ToolDeclaration, ToolError};
use crate::types::messages::ToolParam;
use crate::types::messages::mcp::McpToolsetConfig;
use crate::types::messages::parameters::McpServer;
use crate::types::tools::{McpApprovalMode, McpApprovalPolicy, McpToolParam};
use std::collections::HashSet;

/// Resolve toolsets to the same typed declarations used by Responses discovery.
///
/// # Errors
/// Rejects ambiguous server identities and missing or duplicate toolsets before I/O.
pub fn connector_tools(servers: &[McpServer], tools: &[ToolParam]) -> Result<Vec<ToolDeclaration>, ToolError> {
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
    }
    let mut used = HashSet::new();
    let mut resolved = Vec::new();
    for tool in tools.iter().filter_map(|tool| match tool {
        ToolParam::McpToolset(tool) => Some(tool),
        _ => None,
    }) {
        let server = tool.mcp_server_name.as_str();
        let server = servers
            .iter()
            .find(|candidate| candidate.configuration.name == server)
            .ok_or_else(|| ToolError::Config("mcp_toolset must reference a declared MCP server".to_owned()))?;
        let config = &server.configuration;
        if !used.insert(config.name.as_str()) {
            return Err(ToolError::Config(
                "each MCP server must have exactly one mcp_toolset".to_owned(),
            ));
        }
        resolved.push(ToolDeclaration::Mcp(McpToolParam {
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
            messages_config: Some(McpToolsetConfig {
                default_config: tool.default_config.clone().unwrap_or_default(),
                configs: tool.configs.clone().unwrap_or_default(),
            }),
        }));
    }
    if used.len() != servers.len() {
        return Err(ToolError::Config(
            "each MCP server must have exactly one mcp_toolset".to_owned(),
        ));
    }
    Ok(resolved)
}
