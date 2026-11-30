//! Typed Messages MCP connector declarations and public content projections.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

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

#[derive(Debug, Error)]
#[error("pinned catalogs in mcp_toolset.tools are unsupported for local Messages MCP execution")]
pub(crate) struct UnsupportedPinnedMcpCatalog;

impl MessagesMcpToolset {
    /// Reject pinned catalogs only when converting to a locally executed declaration.
    pub(crate) fn validate_connector(&self) -> Result<(), UnsupportedPinnedMcpCatalog> {
        if self.extra.get("tools").is_some_and(|tools| !tools.is_null()) {
            return Err(UnsupportedPinnedMcpCatalog);
        }
        Ok(())
    }

    pub(crate) fn enabled(&self, name: &str) -> bool {
        self.configs
            .as_ref()
            .and_then(|configs| configs.get(name))
            .and_then(|config| config.enabled)
            .or_else(|| self.default_config.as_ref().and_then(|config| config.enabled))
            .unwrap_or(true)
    }

    pub(crate) fn defer_loading(&self, name: &str) -> bool {
        self.configs
            .as_ref()
            .and_then(|configs| configs.get(name))
            .and_then(|config| config.defer_loading)
            .or_else(|| self.default_config.as_ref().and_then(|config| config.defer_loading))
            .unwrap_or(false)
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
            .filter(|(name, _)| toolset.enabled(name) != default_enabled)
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
        assert!(!tool.enabled("unknown"));
        assert!(tool.defer_loading("unknown"));
        assert!(tool.enabled("enabled"));
        assert!(tool.defer_loading("enabled"));
        assert!(tool.enabled("eager"));
        assert!(!tool.defer_loading("eager"));
        assert!(!tool.enabled("disabled"));
        assert!(!tool.defer_loading("disabled"));
        let defaults: MessagesMcpToolset = serde_json::from_value(json!({"mcp_server_name":"s"})).unwrap();
        assert!(defaults.enabled("any"));
        assert!(!defaults.defer_loading("any"));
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
                assert_eq!(filter.allows(name), tool.enabled(name), "{default}: {name}");
            }
        }
    }
}
