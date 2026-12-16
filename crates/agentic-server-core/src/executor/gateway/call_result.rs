//! Results of gateway calls that are recorded rather than run, and the size checks every result passes.

use super::GatewayCallResult;
use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::executor::response_budget::{ExecutorResponseBudget, RetainedSize};
use crate::tool::ToolOutput;
use crate::tool::handler::{MAX_GATEWAY_TOOL_OUTPUT_BYTES, PlannedResult};
use crate::types::io::InputItem;
use crate::types::io::output::{FunctionToolCall, OutputItem};
use crate::utils::common::serialize_to_string;

/// Records a call its tool answered when it was planned: no permit, timeout or execution. The model-facing output is
/// bounded and budgeted as an executed call's would be, and so is the follow-up item.
pub(super) fn planned_call_result(
    item_index: usize,
    result: &PlannedResult,
    response_budget: &ExecutorResponseBudget,
) -> ExecutorResult<GatewayCallResult> {
    let model_output_len = result.model_output_len();
    enforce_gateway_tool_output_size(model_output_len)?;
    response_budget.consume(model_output_len)?;
    let follow_up_output = result.follow_up_output();
    response_budget.consume(follow_up_output.retained_bytes())?;
    Ok(GatewayCallResult {
        item_index,
        input: result.input_items(),
        public_output: Some(result.completed_output()),
        follow_up_output: Some(follow_up_output),
        omitted: false,
    })
}

pub(super) fn enforce_gateway_tool_output_size(bytes: usize) -> ExecutorResult<()> {
    if bytes > MAX_GATEWAY_TOOL_OUTPUT_BYTES {
        return Err(ExecutorError::StreamError(format!(
            "gateway tool output exceeded {MAX_GATEWAY_TOOL_OUTPUT_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Result for a call that is not executed; the model sees `message` as its tool call output.
pub(super) fn unexecuted_result(
    item_index: usize,
    call: &FunctionToolCall,
    message: &str,
    public_output: Option<OutputItem>,
    omitted: bool,
    response_budget: &ExecutorResponseBudget,
) -> ExecutorResult<GatewayCallResult> {
    let output = execution_error_output(call, message)?;
    enforce_gateway_tool_output_size(output.model_len())?;
    response_budget.consume(output.model_len())?;
    Ok(GatewayCallResult::new(
        item_index,
        vec![InputItem::FunctionCallOutput(output.into())],
        public_output,
        omitted,
    ))
}

pub(super) fn execution_error_output(call: &FunctionToolCall, message: &str) -> ExecutorResult<ToolOutput> {
    let output = serialize_to_string(&serde_json::json!({ "error": message })).map_err(ExecutorError::JsonError)?;
    Ok(ToolOutput::failure(call.call_id.clone(), output))
}
