//! Request-scoped registry construction and connector admission.

use super::MessagesRequestContext;
use crate::executor::ExecutionContext;
use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::executor::messages_connector::{pending_mcp_calls, prepare_registry};
use crate::executor::messages_tools::request_gateway_map;
use crate::tool::ToolRegistry;
use crate::types::messages::GatewayToolMap;

impl MessagesRequestContext {
    /// Admit and discover the same typed declarations used by token counting.
    ///
    /// # Errors
    /// Returns validation, discovery-budget, or serialization errors before inference begins.
    pub async fn prepare_registry(&mut self, exec_ctx: &ExecutionContext) -> ExecutorResult<ToolRegistry> {
        let (registry, map) = prepare_registry(
            &mut self.raw,
            self.typed.tools.as_ref(),
            self.typed.mcp_servers.as_deref(),
            exec_ctx,
        )
        .await?;
        if let Some(gateway_tools) = &map {
            let mut pending = pending_mcp_calls(
                &self.raw,
                &request_gateway_map(&exec_ctx.messages_gateway_tools, &registry),
            )?;
            for call in &mut pending {
                let name = gateway_tools
                    .mcp_internal_name(&call.server_name, &call.name)
                    .filter(|name| registry.lookup(name).is_some_and(|entry| entry.ownership.is_gateway()))
                    .ok_or_else(|| {
                        ExecutorError::InvalidRequest(
                            "pending MCP tool must remain enabled in the continuation request".to_owned(),
                        )
                    })?;
                call.name = name.to_owned();
            }
            self.pending_mcp = pending;
        }
        self.gateway_tools = map;
        Ok(registry)
    }

    #[must_use]
    pub fn gateway_tools_or<'a>(&'a self, fallback: &'a GatewayToolMap) -> &'a GatewayToolMap {
        self.gateway_tools.as_ref().unwrap_or(fallback)
    }
}
