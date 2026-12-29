//! The MCP calls a request approves, which run before the turn's first inference round.

use super::AgentTurn;
use crate::executor::error::ExecutorResult;
use crate::executor::gateway::{execute_and_emit_output_calls, public_output_items};
use crate::executor::response_budget::ExecutorResponseBudget;
use crate::tool::{McpApprovalError, ToolError, ToolRegistry};
use crate::types::event::MessageStatus;
use crate::types::io::{FunctionToolCall, McpApprovalRequest, OutputItem};
use crate::utils::uuid7_str;

impl AgentTurn<'_> {
    /// Runs the MCP calls this request approved, before its first inference round, and returns their public items. They
    /// complete the round that asked for approval: the model reads each call and its result. As on `OpenAI`, they do not
    /// relax `tool_choice`: the first inference round of the turn gets the request's choice.
    pub(in crate::executor::engine) async fn run_approved_calls(
        &mut self,
        output_offset: usize,
        response_budget: &ExecutorResponseBudget,
    ) -> ExecutorResult<Vec<OutputItem>> {
        let Some(approved) = self.pipeline.request.approved_mcp_calls.take() else {
            return Ok(Vec::new());
        };
        let calls = approved
            .iter()
            .map(|request| approved_call(request, &self.registry))
            .collect::<ExecutorResult<Vec<_>>>()?;
        let mut results = execute_and_emit_output_calls(
            &calls,
            &self.registry,
            output_offset,
            self.exec_ctx,
            response_budget,
            &mut self.tool_call_budget,
            self.pipeline.relay_mut(),
        )
        .await?;
        for result in &mut results {
            if let Some(OutputItem::McpCall(call)) = &mut result.public_output {
                call.approval_request_id = approved.get(result.item_index).map(|request| request.id.clone());
            }
        }
        let output = public_output_items(&calls, false, &self.registry, &results)?;
        if self.tool_call_budget.has_refused() {
            self.pipeline.withhold_builtin_tools();
        }
        self.append_round_input(&calls, &output, false);
        self.record_gateway_results(results);
        Ok(output)
    }
}

/// The call an approved request asks for, under the name its tool has in this request's registry. The arguments are the
/// ones the client approved.
///
/// # Errors
/// [`McpApprovalError::ToolUnavailable`] when the request no longer declares the server or allows the tool, or when no
/// tool search has loaded it.
fn approved_call(request: &McpApprovalRequest, registry: &ToolRegistry) -> ExecutorResult<OutputItem> {
    let tool = registry
        .mcp_tool_by_identity(&request.server_label, &request.name)
        .filter(|tool| !registry.is_deferred(&tool.internal_name))
        .ok_or_else(|| {
            ToolError::from(McpApprovalError::ToolUnavailable {
                server_label: request.server_label.clone(),
                tool_name: request.name.clone(),
            })
        })?;
    Ok(OutputItem::FunctionCall(FunctionToolCall {
        agent: None,
        id: uuid7_str("fc_"),
        call_id: uuid7_str("call_"),
        name: tool.internal_name.clone(),
        namespace: None,
        arguments: request.arguments.clone(),
        status: MessageStatus::Completed,
        async_execution: false,
    }))
}
