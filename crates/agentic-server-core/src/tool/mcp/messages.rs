//! Cross-declaration checks for the local Messages MCP connector.
use crate::tool::ToolError;
use crate::types::messages::ToolParam;
use crate::types::messages::parameters::McpServer;
use std::collections::HashSet;

/// Validate the locally executed connector's paired servers and toolsets.
///
/// # Errors
/// Rejects ambiguous server identities and missing or duplicate toolsets before I/O.
pub(crate) fn validate_connector(servers: &[McpServer], tools: &[ToolParam]) -> Result<(), ToolError> {
    let mut names = HashSet::new();
    for server in servers {
        let config = &server.configuration;
        if !names.insert(config.name.as_str()) {
            return Err(ToolError::Config("MCP server names must be unique".to_owned()));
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn connector_rejects_ambiguous_and_unused_servers() {
        let server: McpServer =
            serde_json::from_value(json!({"type":"url", "name":"s", "url":"https://example.com/mcp"})).unwrap();
        let tool: ToolParam = serde_json::from_value(json!({"type":"mcp_toolset", "mcp_server_name":"s"})).unwrap();
        assert!(validate_connector(std::slice::from_ref(&server), std::slice::from_ref(&tool)).is_ok());
        assert!(validate_connector(&[server.clone(), server.clone()], std::slice::from_ref(&tool)).is_err());
        assert!(validate_connector(std::slice::from_ref(&server), &[tool.clone(), tool.clone()]).is_err());
        assert!(validate_connector(std::slice::from_ref(&server), &[]).is_err());
        assert!(validate_connector(&[], std::slice::from_ref(&tool)).is_err());
    }
}
