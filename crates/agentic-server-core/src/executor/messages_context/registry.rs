//! Request-scoped registry construction and connector admission.

use super::{MessagesRequestContext, MessagesRequestPurpose};
use crate::executor::error::ExecutorResult;
use crate::executor::messages_connector::{ConnectorMode, pending_mcp_calls, prepare_registry};
use crate::executor::{
    BoxStream, ExecutionContext, MessagesResponse, MessagesUpstream, run_messages_loop, run_messages_stream,
};
use crate::tool::ToolRegistry;
use bytes::Bytes;
use std::sync::Arc;

impl MessagesRequestContext {
    /// Admit and discover the same typed declarations used by token counting.
    ///
    /// # Errors
    /// Returns validation, discovery-budget, or serialization errors before inference begins.
    pub async fn prepare_registry(&mut self, exec_ctx: &ExecutionContext) -> ExecutorResult<ToolRegistry> {
        let registry = prepare_registry(
            self.connector_mode,
            &mut self.input.options,
            self.typed.tools.as_ref(),
            self.typed.mcp_servers.as_deref(),
            exec_ctx,
        )
        .await?;
        self.upstream_changed |= self.connector_mode == ConnectorMode::Local;
        if self.purpose == MessagesRequestPurpose::Generate && self.connector_mode != ConnectorMode::Passthrough {
            self.pending_mcp = pending_mcp_calls(&self.input.messages, &registry, &exec_ctx.messages.gateway_tools)?;
        }
        Ok(registry)
    }
}

/// The response produced by a locally executed Messages turn.
pub enum MessagesTurn {
    Json(MessagesResponse<Bytes>),
    Stream(MessagesResponse<BoxStream>),
}

impl MessagesRequestContext {
    /// Admit the tool registry for this turn before selecting its execution loop.
    ///
    /// # Errors
    /// Returns admission or upstream errors before writing a client response.
    pub async fn execute(
        mut self,
        exec_ctx: Arc<ExecutionContext>,
        upstream: MessagesUpstream,
    ) -> ExecutorResult<MessagesTurn> {
        let registry = self.prepare_registry(&exec_ctx).await?;
        if self.stream() {
            let response = run_messages_stream(self, Arc::new(registry), exec_ctx, upstream).await?;
            Ok(MessagesTurn::Stream(response))
        } else {
            let response = run_messages_loop(self, &registry, &exec_ctx, &upstream).await?;
            Ok(MessagesTurn::Json(MessagesResponse {
                headers: response.headers,
                body: Bytes::from(serde_json::to_vec(&response.body)?),
            }))
        }
    }
}
