//! The MCP calls a request approves, which run before the turn's first inference round.

use std::borrow::Cow;

use super::AgentTurn;
use crate::executor::error::ExecutorResult;
use crate::executor::gateway::{execute_and_emit_output_calls, public_output_items};
use crate::executor::mcp_approval::{ApprovalLedger, approved_call};
use crate::executor::response_budget::ExecutorResponseBudget;
use crate::types::io::OutputItem;

impl AgentTurn<'_> {
    /// Runs the MCP calls this request approved, before its first inference round, and returns their public items. They
    /// complete the round that asked for approval: the model reads each call and its result, and `tool_choice` is
    /// relaxed as after any tool round, also when every request was refused.
    pub(in crate::executor::engine) async fn run_approved_calls(
        &mut self,
        output_offset: usize,
        response_budget: &ExecutorResponseBudget,
    ) -> ExecutorResult<Vec<OutputItem>> {
        let request = &self.pipeline.request;
        let sent = &request.original_request.input;
        if !sent.has_mcp_approval_response() {
            return Ok(Vec::new());
        }
        let history: Vec<_> = request
            .enriched_request
            .input
            .input_items()
            .map(Cow::into_owned)
            .collect();
        let (request_ids, calls): (Vec<_>, Vec<_>) = ApprovalLedger::scan(&history)?
            .approved_by(sent)
            .into_iter()
            .map(|request| Ok((request.id.as_str(), approved_call(request, &self.registry)?)))
            .collect::<ExecutorResult<Vec<_>>>()?
            .into_iter()
            .unzip();
        let registry = self.registry.approving(&calls);
        let mut results = execute_and_emit_output_calls(
            &calls,
            &registry,
            output_offset,
            self.exec_ctx,
            response_budget,
            &mut self.tool_call_budget,
            self.pipeline.relay_mut(),
        )
        .await?;
        for result in &mut results {
            if let Some(OutputItem::McpCall(call)) = &mut result.public_output {
                call.approval_request_id = request_ids.get(result.item_index).map(|id| (*id).to_owned());
            }
        }
        let output = public_output_items(&calls, false, &registry, &results)?;
        if self.tool_call_budget.has_refused() {
            self.pipeline.withhold_builtin_tools();
        }
        self.append_round_input(&calls, &output, false);
        self.record_gateway_results(results);
        Ok(output)
    }
}
