//! Typed Messages MCP connector declarations and public content projections.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::GatewayToolResult;
use super::parameters::{CacheControl, RequestField};
use crate::types::tools::McpToolFilter;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct McpToolConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defer_loading: Option<bool>,
}

impl MessagesMcpToolset {
    pub(crate) fn effective(&self, name: &str) -> (bool, bool) {
        let config = self.configs.as_ref().and_then(|configs| configs.get(name));
        (
            config
                .and_then(|c| c.enabled)
                .or_else(|| self.default_config.as_ref().and_then(|config| config.enabled))
                .unwrap_or(true),
            config
                .and_then(|c| c.defer_loading)
                .or_else(|| self.default_config.as_ref().and_then(|config| config.defer_loading))
                .unwrap_or(false),
        )
    }
}

impl From<&MessagesMcpToolset> for McpToolFilter {
    fn from(toolset: &MessagesMcpToolset) -> Self {
        let default_enabled = toolset
            .default_config
            .as_ref()
            .and_then(|config| config.enabled)
            .unwrap_or(true);
        let exceptions = toolset
            .configs
            .iter()
            .flat_map(|configs| configs.iter())
            .filter(|(_, config)| config.enabled.is_some_and(|enabled| enabled != default_enabled))
            .map(|(name, _)| name.clone())
            .collect();
        if default_enabled {
            Self::Deny(exceptions)
        } else {
            Self::Allow(exceptions)
        }
    }
}

/// A supported MCP toolset declaration. It deliberately has no function name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MessagesMcpToolset {
    pub mcp_server_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_config: Option<McpToolConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configs: Option<HashMap<String, McpToolConfig>>,
    #[serde(default, skip_serializing_if = "RequestField::is_missing")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<CacheControl>))]
    pub cache_control: RequestField<CacheControl>,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

/// A pending connector call carried by a mixed-turn continuation.
/// Object arguments are retained verbatim; execution identity is resolved against
/// the current request registry before this call can be dispatched.
#[derive(Debug, Deserialize)]
pub(crate) struct PendingMcpCall {
    pub id: String,
    pub name: String,
    pub server_name: String,
    pub input: Map<String, Value>,
}

/// Public Messages projections; execution and call IDs stay in the shared tool path.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpContentBlock {
    McpToolUse {
        id: String,
        name: String,
        server_name: String,
        input: Value,
    },
    McpToolResult {
        tool_use_id: String,
        is_error: bool,
        content: Vec<McpTextBlock>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct McpTextBlock {
    #[serde(rename = "type")]
    kind: McpTextKind,
    text: String,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum McpTextKind {
    Text,
}

impl McpContentBlock {
    #[must_use]
    pub fn input_json(&self) -> Option<String> {
        match self {
            Self::McpToolUse { input, .. } => Some(input.to_string()),
            Self::McpToolResult { .. } => None,
        }
    }

    #[must_use]
    pub fn with_empty_input(mut self) -> Self {
        if let Self::McpToolUse { input, .. } = &mut self {
            *input = serde_json::json!({});
        }
        self
    }

    #[must_use]
    pub fn result(result: &GatewayToolResult) -> Self {
        Self::McpToolResult {
            tool_use_id: result.tool_use_id.clone(),
            is_error: result.is_error,
            content: vec![McpTextBlock {
                kind: McpTextKind::Text,
                text: result.content.clone(),
            }],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::mcp::messages::validate_connector;
    use crate::types::messages::ToolParam;
    use crate::types::messages::parameters::McpServer;
    use serde_json::json;

    #[test]
    fn tool_settings_merge_each_field_independently() {
        let tool: ToolParam = serde_json::from_value(json!({"type":"mcp_toolset", "mcp_server_name":"s",
            "default_config":{"enabled":false, "defer_loading":true},
            "configs":{"enabled":{"enabled":true}, "eager":{"enabled":true,"defer_loading":false}, "disabled":{"defer_loading":false}}
        })).unwrap();
        let ToolParam::McpToolset(tool) = tool else {
            panic!("expected MCP toolset")
        };
        assert_eq!(tool.effective("unknown"), (false, true));
        assert_eq!(tool.effective("enabled"), (true, true));
        assert_eq!(tool.effective("eager"), (true, false));
        assert_eq!(tool.effective("disabled"), (false, false));
        let defaults: MessagesMcpToolset = serde_json::from_value(json!({"mcp_server_name":"s"})).unwrap();
        assert_eq!(defaults.effective("any"), (true, false));
    }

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
        let mut invalid = server;
        invalid.configuration.url = "http://example.com/mcp".to_owned();
        assert!(validate_connector(&[invalid], &[tool]).is_err());
    }

    #[test]
    fn neutral_filter_preserves_enabled_selection_without_carrying_loading_policy() {
        for default in [json!(null), json!(true), json!(false)] {
            let tool: MessagesMcpToolset = serde_json::from_value(json!({
                "mcp_server_name":"s",
                "default_config":{"enabled":default,"defer_loading":true},
                "configs":{
                    "enabled":{"enabled":true},
                    "disabled":{"enabled":false},
                    "inherited":{"defer_loading":false}
                }
            }))
            .unwrap();
            let filter = McpToolFilter::from(&tool);
            for name in ["enabled", "disabled", "inherited", "unknown"] {
                assert_eq!(filter.allows(name), tool.effective(name).0, "{default}: {name}");
            }
        }
    }
}
