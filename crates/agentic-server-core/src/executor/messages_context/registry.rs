//! Request-scoped registry construction and connector admission.

use super::{MessagesRequestContext, MessagesRequestPurpose};
use crate::executor::ExecutionContext;
use crate::executor::error::ExecutorResult;
use crate::executor::messages_connector::{ConnectorMode, pending_mcp_calls, prepare_registry};
use crate::tool::ToolRegistry;

impl MessagesRequestContext {
    /// Admit and discover the same typed declarations used by token counting.
    ///
    /// # Errors
    /// Returns validation, discovery-budget, or serialization errors before inference begins.
    pub async fn prepare_registry(&mut self, exec_ctx: &ExecutionContext) -> ExecutorResult<ToolRegistry> {
        let mode = ConnectorMode::from_declarations(self.tools(), self.typed.mcp_servers.as_deref(), &self.raw);
        let registry = prepare_registry(
            &mut self.raw,
            self.typed.tools.as_ref(),
            self.typed.mcp_servers.as_deref(),
            exec_ctx,
        )
        .await?;
        self.upstream_changed |= mode == ConnectorMode::Local;
        if self.purpose == MessagesRequestPurpose::Generate && mode != ConnectorMode::Passthrough {
            self.pending_mcp = pending_mcp_calls(&self.raw, &registry, &exec_ctx.messages_gateway_tools)?;
        }
        Ok(registry)
    }
}
