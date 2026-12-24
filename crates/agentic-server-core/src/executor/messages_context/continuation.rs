//! Resumed MCP outputs and fulfilled tool-choice transitions for Messages history.

use super::MessagesRequestContext;
use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::types::messages::tool_call::MessagesToolCall;
use crate::types::messages::{GatewayToolResult, MessageContent};

impl MessagesRequestContext {
    pub(in crate::executor) fn take_pending_mcp(&mut self) -> Vec<MessagesToolCall> {
        std::mem::take(&mut self.pending_mcp)
    }

    /// Add resumed outputs to the existing client-result message, without repeating calls.
    pub(in crate::executor) fn complete_pending_mcp(&mut self, results: &[GatewayToolResult]) -> ExecutorResult<()> {
        let messages = &mut self.input.messages;
        if let Some(choice) = &mut self.input.tool_choice
            && let Some(MessageContent::Blocks(assistant)) = messages
                .iter()
                .rev()
                .find(|message| message.role == "assistant")
                .map(|message| &message.content)
            && choice.fulfilled_by(assistant, results)
        {
            choice.relax();
        }
        let Some(MessageContent::Blocks(content)) = messages.last_mut().map(|message| &mut message.content) else {
            return Err(ExecutorError::InvalidRequest(
                "pending MCP continuation has no client results".to_owned(),
            ));
        };
        content.extend(results.iter().cloned().map(Into::into));
        Ok(())
    }
}
