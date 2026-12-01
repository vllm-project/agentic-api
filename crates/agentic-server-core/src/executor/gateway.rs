mod admission;
#[cfg(test)]
#[path = "gateway/admission_tests.rs"]
mod admission_tests;
mod lifecycle;
mod policy;
mod public_output;
mod timing;

pub(crate) use admission::BuiltInToolCallBudget;
use lifecycle::emit_calls_in_order;
pub(super) use lifecycle::{
    emit_gateway_completed_events, emit_gateway_start_events, emit_response_start_events, relay_round_events,
};
pub(crate) use policy::GatewaySchedulerPolicy;
#[cfg(test)]
pub(super) use policy::MAX_CONCURRENT_MATERIALIZATIONS;
pub(super) use public_output::{
    GatewayPublicOutputSource, compaction_event_plans, mcp_list_tools_event_plans, public_output_items,
};

use std::num::NonZeroU64;
use std::time::Duration;

use std::future::Future;

use futures::stream::FuturesOrdered;
use tokio::sync::Semaphore;

use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::executor::relay::StreamRelay;
use crate::executor::request::ExecutionContext;
use crate::executor::response_budget::{ExecutorResponseBudget, RetainedSize};
use crate::executor::telemetry::metrics::ExecutorMetrics;
use crate::tool::handler::{MAX_GATEWAY_TOOL_OUTPUT_BYTES, PlannedResult};
use crate::tool::{GatewayBinding, ToolError, ToolOutput, ToolOwnership, ToolRegistry, ToolType};
use crate::types::io::output::{FunctionToolCall, GatewayCallStatus};
use crate::types::io::{InputItem, OutputItem};
use crate::utils::common::serialize_to_string;

/// Per-call budget; expiry yields a model-facing error. `Duration::ZERO` disables it.
/// Total request latency can span multiple rounds and calls.
const GATEWAY_TOOL_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub(super) struct GatewayCallResult {
    pub(super) item_index: usize,
    /// Model-facing continuation items; history retains the public output instead.
    pub(super) input: Vec<InputItem>,
    pub(super) public_output: Option<OutputItem>,
    /// A second public item at the next output index (a hosted `tool_search_output`).
    pub(super) follow_up_output: Option<OutputItem>,
    /// A call refused by `max_tool_calls` that the public response does not show.
    pub(super) omitted: bool,
}

impl GatewayCallResult {
    fn new(item_index: usize, input: Vec<InputItem>, public_output: Option<OutputItem>, omitted: bool) -> Self {
        Self {
            item_index,
            input,
            public_output,
            follow_up_output: None,
            omitted,
        }
    }
}

#[derive(Clone)]
pub(super) struct GatewayEventPlan {
    output_index: u32,
    started_output: Option<OutputItem>,
    completed_output: Option<OutputItem>,
    /// Complete at planning time; emitted after `completed_output` at the next index.
    follow_up_output: Option<OutputItem>,
    arguments: Option<String>,
}

#[derive(Clone)]
enum GatewayExecutionPlan {
    Bound(GatewayBinding),
    MissingHandler,
}

/// One gateway-owned call planned from the model output.
///
/// Execution and lifecycle data live in the same slot so their positional
/// relationship cannot diverge.
#[derive(Clone)]
struct GatewayCallPlan {
    tool_type: crate::tool::ToolType,
    item_index: usize,
    call: FunctionToolCall,
    execution: GatewayExecutionPlan,
    /// The response's `max_tool_calls` limit when admission refused this call;
    /// a refused call is never executed.
    refused: Option<NonZeroU64>,
    /// The call's result when its tool knows it at planning time; such a call is recorded, never executed.
    planned_result: Option<PlannedResult>,
    events: GatewayEventPlan,
}

/// Plans and executes one model-output round of gateway-owned calls.
///
/// The scheduler is the single source of gateway-call membership, original
/// item indexes, public output indexes, execution bindings, and lifecycle
/// plans. Tool handlers provide typed lifecycle projections; the scheduler
/// assigns protocol positions and emits the resulting events.
pub(super) struct GatewayScheduler {
    calls: Vec<GatewayCallPlan>,
    /// Item indexes of refused calls without a public item, in ascending order.
    omitted_items: Vec<usize>,
    /// Item indexes of calls with a follow-up public item, in ascending order.
    expanded_items: Vec<usize>,
    policy: GatewaySchedulerPolicy,
    timeout: Duration,
    /// Times each executed call as an `agentic.stage.duration` sample.
    metrics: Option<ExecutorMetrics>,
}

impl GatewayScheduler {
    /// Plans this round's gateway calls, admitting each against the response's
    /// `max_tool_calls` budget in output order before any call executes.
    pub(super) fn plan_with_budget(
        output_items: &[OutputItem],
        registry: &ToolRegistry,
        output_offset: usize,
        policy: GatewaySchedulerPolicy,
        budget: &mut BuiltInToolCallBudget,
    ) -> Self {
        Self::plan_with_timeout(
            output_items,
            registry,
            output_offset,
            policy,
            GATEWAY_TOOL_TIMEOUT,
            budget,
        )
    }

    fn plan_with_timeout(
        output_items: &[OutputItem],
        registry: &ToolRegistry,
        output_offset: usize,
        policy: GatewaySchedulerPolicy,
        timeout: Duration,
        budget: &mut BuiltInToolCallBudget,
    ) -> Self {
        let mut omitted_items = Vec::new();
        let mut expanded_items = Vec::new();
        let calls = output_items
            .iter()
            .enumerate()
            .filter_map(|(item_index, item)| {
                let OutputItem::FunctionCall(call) = item else {
                    return None;
                };
                let entry = registry.lookup(&call.name)?;
                let ToolOwnership::Gateway(binding) = &entry.ownership else {
                    return None;
                };

                let (started_output, planned_result) = binding
                    .as_ref()
                    .map(|binding| binding.plan_gateway_events(call).into_parts())
                    .unwrap_or_default();
                // Earlier omitted calls have no public position; earlier
                // follow-up items take one more.
                let public_index = output_offset
                    .saturating_add(item_index - omitted_items.len())
                    .saturating_add(expanded_items.len());
                let execution = binding
                    .as_ref()
                    .map_or(GatewayExecutionPlan::MissingHandler, |binding| {
                        GatewayExecutionPlan::Bound(binding.clone())
                    });
                // A hosted search (the one search the gateway runs) does not count toward `max_tool_calls`.
                let admission = if entry.tool_type == ToolType::ToolSearch {
                    admission::Admission::Dispatch
                } else {
                    budget.admit()
                };
                let (refused, started_output, completed_output) = match admission {
                    admission::Admission::Dispatch => (None, started_output, None),
                    admission::Admission::Refuse { limit, visible } => {
                        let shown = started_output
                            .as_ref()
                            .filter(|_| visible)
                            .and_then(admission::refused_output);
                        if shown.is_some() {
                            budget.mark_refusal_shown();
                        } else {
                            omitted_items.push(item_index);
                        }
                        (Some(limit), started_output.filter(|_| shown.is_some()), shown)
                    }
                };
                // A call no executor can run has no public item, so like a hidden refusal it leaves the public
                // output and history; the model still sees its error output.
                if binding.is_none() && refused.is_none() {
                    omitted_items.push(item_index);
                }
                let planned_result = planned_result.filter(|_| refused.is_none());
                let follow_up_output = planned_result.as_ref().map(PlannedResult::follow_up_output);
                if follow_up_output.is_some() {
                    expanded_items.push(item_index);
                }
                Some(GatewayCallPlan {
                    tool_type: entry.tool_type,
                    item_index,
                    call: call.clone(),
                    execution,
                    refused,
                    planned_result,
                    events: GatewayEventPlan {
                        output_index: u32::try_from(public_index).unwrap_or(u32::MAX),
                        started_output,
                        completed_output,
                        follow_up_output,
                        arguments: Some(call.arguments.clone()),
                    },
                })
            })
            .collect();
        Self {
            calls,
            omitted_items,
            expanded_items,
            policy,
            timeout,
            metrics: None,
        }
    }

    /// Position of an output item among this round's public items, or `None`
    /// for a refused call the public response omits.
    pub(super) fn public_item_index(&self, item_index: usize) -> Option<usize> {
        match self.omitted_items.binary_search(&item_index) {
            Ok(_) => None,
            Err(omitted_before) => {
                let expanded_before = self.expanded_items.partition_point(|expanded| *expanded < item_index);
                Some(item_index - omitted_before + expanded_before)
            }
        }
    }

    pub(super) fn event_plans(&self) -> impl Iterator<Item = &GatewayEventPlan> {
        self.calls.iter().map(|call| &call.events)
    }

    pub(super) fn event_plan(&self, call_index: usize) -> Option<&GatewayEventPlan> {
        self.calls.get(call_index).map(|call| &call.events)
    }

    pub(super) fn call_index_for_item(&self, item_index: usize) -> Option<usize> {
        self.calls
            .binary_search_by_key(&item_index, |call| call.item_index)
            .ok()
    }

    /// Number of leading scheduled calls whose start lifecycle may be emitted
    /// before execution without overtaking an earlier client-owned call or a
    /// follow-up item.
    pub(super) fn initial_event_run_len(&self, output_items: &[OutputItem], registry: &ToolRegistry) -> usize {
        let Some(first) = self.calls.first().map(|call| call.item_index) else {
            return 0;
        };
        if output_items[..first]
            .iter()
            .any(|item| matches!(item, OutputItem::FunctionCall(call) if registry.is_client_custom_name(&call.name)))
        {
            return 0;
        }
        let contiguous = self
            .calls
            .iter()
            .enumerate()
            .take_while(|(offset, call)| call.item_index == first.saturating_add(*offset))
            .count();
        contiguous.min(self.start_run_end(0))
    }

    /// End (exclusive) of the calls from `from` that can be announced without a
    /// later call overtaking a follow-up item: the run ends with the first call
    /// that has one, because that item takes the next public index.
    pub(super) fn start_run_end(&self, from: usize) -> usize {
        self.calls
            .get(from..)
            .and_then(|calls| calls.iter().position(|call| call.events.follow_up_output.is_some()))
            .map_or(self.calls.len(), |offset| from + offset + 1)
    }

    /// Runs the planned calls concurrently within `execution_slots` and yields each
    /// result in call order as soon as that call and every earlier one finished,
    /// so a round's lifecycle events never wait for its slowest call.
    pub(super) fn results_in_order<'a>(
        &'a self,
        execution_slots: &'a Semaphore,
        response_budget: &'a ExecutorResponseBudget,
    ) -> FuturesOrdered<impl Future<Output = ExecutorResult<GatewayCallResult>> + 'a> {
        self.calls
            .iter()
            .cloned()
            .map(|call| self.resolve_call(call, execution_slots, response_budget))
            .collect()
    }

    pub(super) fn call_count(&self) -> usize {
        self.calls.len()
    }

    /// Answers a refused call with the limit message; it never executes, so it
    /// opens no tool execution span.
    async fn resolve_call(
        &self,
        plan: GatewayCallPlan,
        execution_slots: &Semaphore,
        response_budget: &ExecutorResponseBudget,
    ) -> ExecutorResult<GatewayCallResult> {
        let Some(limit) = plan.refused else {
            return self.timed_run(plan, execution_slots, response_budget).await;
        };
        // Admission never refuses a hosted search, whose model input must pair a call with its output.
        debug_assert_ne!(plan.tool_type, ToolType::ToolSearch);
        let message = admission::limit_reached_message(limit);
        let omitted = plan.events.completed_output.is_none();
        let public_output = plan.events.completed_output;
        unexecuted_result(
            plan.item_index,
            &plan.call,
            &message,
            public_output,
            omitted,
            response_budget,
        )
    }

    #[tracing::instrument(name = "agentic.tool.execute", skip_all, fields(
        agentic.tool.r#type = super::telemetry::stages::tool_type(plan.tool_type)
    ))]
    async fn run_one(
        &self,
        plan: GatewayCallPlan,
        execution_slots: &Semaphore,
        response_budget: &ExecutorResponseBudget,
    ) -> ExecutorResult<(GatewayCallResult, GatewayCallStatus)> {
        let GatewayCallPlan {
            tool_type,
            item_index,
            call,
            execution,
            planned_result,
            events,
            ..
        } = plan;
        let GatewayExecutionPlan::Bound(binding) = execution else {
            if tool_type == ToolType::ToolSearch {
                // A hosted search entry is always bound; an unbound one would
                // leave the model an output without its call.
                return Err(ExecutorError::Tool(ToolError::Config(
                    "hosted tool_search has no bound catalog".to_owned(),
                )));
            }
            let message = format!("gateway tool '{}' has no registered handler", call.name);
            return unexecuted_result(item_index, &call, &message, None, true, response_budget)
                .map(|result| (result, GatewayCallStatus::Failed));
        };

        if let Some(result) = planned_result {
            return planned_call_result(item_index, &result, events.follow_up_output, response_budget)
                .map(|result| (result, GatewayCallStatus::Completed));
        }
        let _permits = self.policy.acquire_execution_permits(&binding, execution_slots).await;

        let dispatched = if self.timeout.is_zero() {
            binding.execute(&call.call_id, &call.name, &call.arguments).await
        } else {
            match tokio::time::timeout(
                self.timeout,
                binding.execute(&call.call_id, &call.name, &call.arguments),
            )
            .await
            {
                Ok(output) => output,
                Err(_elapsed) => Err(ToolError::Execution(format!(
                    "gateway tool '{}' timed out after {:?}",
                    call.name, self.timeout
                ))),
            }
        };
        let (output, status) = match dispatched {
            Ok(output) => (output, GatewayCallStatus::Completed),
            Err(ToolError::FileSearch(error)) => (
                execution_error_output(&call, &error.public_message())?,
                GatewayCallStatus::Failed,
            ),
            Err(ToolError::Execution(message) | ToolError::Config(message)) => {
                (execution_error_output(&call, &message)?, GatewayCallStatus::Failed)
            }
            Err(
                error @ (ToolError::MissingOutput { .. }
                | ToolError::UnknownCallOutput { .. }
                | ToolError::UnknownParameter { .. }
                | ToolError::InvalidUpstreamToolSearch
                | ToolError::UpstreamWithheldFunctionCall),
            ) => return Err(ExecutorError::from(error)),
        };
        enforce_gateway_tool_output_size(output.output.len())?;
        response_budget.consume(output.output.len())?;
        let public_output = binding.public_output(&call, &output, status);
        let result = GatewayCallResult::new(
            item_index,
            vec![InputItem::FunctionCallOutput(output.into())],
            public_output,
            false,
        );
        Ok((result, status))
    }
}

/// Records a call its tool answered when it was planned: no permit, timeout or execution. The model-facing output is
/// bounded and budgeted as an executed call's would be, and so is the follow-up item.
fn planned_call_result(
    item_index: usize,
    result: &PlannedResult,
    follow_up_output: Option<OutputItem>,
    response_budget: &ExecutorResponseBudget,
) -> ExecutorResult<GatewayCallResult> {
    let model_output_len = result.model_output_len();
    enforce_gateway_tool_output_size(model_output_len)?;
    response_budget.consume(model_output_len)?;
    if let Some(follow_up) = &follow_up_output {
        response_budget.consume(follow_up.retained_bytes())?;
    }
    Ok(GatewayCallResult {
        item_index,
        input: result.input_items(),
        public_output: Some(result.completed_output()),
        follow_up_output,
        omitted: false,
    })
}

fn enforce_gateway_tool_output_size(bytes: usize) -> ExecutorResult<()> {
    if bytes > MAX_GATEWAY_TOOL_OUTPUT_BYTES {
        return Err(ExecutorError::StreamError(format!(
            "gateway tool output exceeded {MAX_GATEWAY_TOOL_OUTPUT_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Result for a call that is not executed; the model sees `message` as its tool call output.
fn unexecuted_result(
    item_index: usize,
    call: &FunctionToolCall,
    message: &str,
    public_output: Option<OutputItem>,
    omitted: bool,
    response_budget: &ExecutorResponseBudget,
) -> ExecutorResult<GatewayCallResult> {
    let output = execution_error_output(call, message)?;
    enforce_gateway_tool_output_size(output.output.len())?;
    response_budget.consume(output.output.len())?;
    Ok(GatewayCallResult::new(
        item_index,
        vec![InputItem::FunctionCallOutput(output.into())],
        public_output,
        omitted,
    ))
}

fn execution_error_output(call: &FunctionToolCall, message: &str) -> ExecutorResult<ToolOutput> {
    let output = serialize_to_string(&serde_json::json!({ "error": message })).map_err(ExecutorError::JsonError)?;
    Ok(ToolOutput::failure(call.call_id.clone(), output))
}

/// Plan, execute and relay one round's gateway calls under the execution
/// context's scheduler policy, timing each call with its metrics.
pub(super) async fn execute_and_emit_output_calls(
    output_items: &[OutputItem],
    registry: &ToolRegistry,
    output_offset: usize,
    exec_ctx: &ExecutionContext,
    response_budget: &ExecutorResponseBudget,
    tool_call_budget: &mut BuiltInToolCallBudget,
    relay: &mut StreamRelay,
) -> ExecutorResult<Vec<GatewayCallResult>> {
    let policy = exec_ctx.gateway_scheduler_policy.clone();
    let scheduler = GatewayScheduler::plan_with_budget(output_items, registry, output_offset, policy, tool_call_budget)
        .with_metrics(&exec_ctx.metrics);
    emit_calls_in_order(&scheduler, response_budget, relay).await
}

#[cfg(test)]
mod tests {
    use super::GatewayCallResult;
    use super::lifecycle::drive_in_order;
    use crate::config::DEFAULT_MAX_RETAINED_RESPONSE_BYTES;
    use crate::executor::error::ExecutorResult;
    use crate::executor::gateway_accumulator::StreamEvent;
    use crate::executor::pipeline::test_support::ingest_lenient_to_eof;
    use crate::executor::relay::{RelayLimits, StreamRelay};
    use crate::types::io::output::{FunctionToolCall, McpListTool, McpListTools};
    use crate::types::io::{
        CodeInterpreterCall, CodeInterpreterCallOutput, CodeInterpreterCallStatus, CompactionItem, InOutItem,
        InputItem, McpCallStatus,
    };
    use futures::StreamExt;
    use tokio::sync::{Notify, Semaphore, mpsc};

    /// Runs a planned round on the non-deferred production path, discarding its events.
    pub(super) async fn run_round(
        scheduler: &GatewayScheduler,
        response_budget: &ExecutorResponseBudget,
    ) -> ExecutorResult<Vec<GatewayCallResult>> {
        super::emit_calls_in_order(scheduler, response_budget, &mut StreamRelay::detached()).await
    }

    fn parse_named_sse_event(content: &str) -> Value {
        let body = content.strip_suffix("\n\n").expect("SSE event terminator");
        let (event_line, data_line) = body.split_once('\n').expect("named SSE event and data lines");
        let event_name = event_line.strip_prefix("event: ").expect("SSE event prefix");
        let data = data_line.strip_prefix("data: ").expect("SSE data prefix");
        let event = serde_json::from_str::<Value>(data).expect("event JSON");
        assert_eq!(event["type"].as_str(), Some(event_name));
        event
    }

    use std::future;
    use std::iter;
    use std::num::NonZeroUsize;
    use std::pin::Pin;
    use std::slice;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use serde_json::Value;

    use super::{
        BuiltInToolCallBudget, GatewayCallPlan, GatewayEventPlan, GatewayExecutionPlan, GatewayScheduler,
        GatewaySchedulerPolicy, MAX_CONCURRENT_MATERIALIZATIONS, PlannedResult,
    };
    use crate::executor::response_budget::ExecutorResponseBudget;
    use crate::tool::ToolDeclaration;
    use crate::tool::web_search;
    use crate::tool::{
        GatewayBinding, GatewayExecutor, GatewayExecutors, ToolError, ToolHandler, ToolOutput, ToolRegistry, ToolType,
    };
    use crate::types::io::OutputItem;
    use crate::types::io::output::GatewayCallStatus;
    use crate::types::io::tools::FunctionTool;
    use crate::types::tools::{ResponsesTool, WebSearchToolParam};

    /// A gateway executor that sleeps ~50ms — comfortably longer than the tiny
    /// timeout the test injects, forcing the timeout path without a paused clock.
    struct SlowExecutor;

    impl ToolHandler for SlowExecutor {
        type ToolParams = WebSearchToolParam;

        fn tool_type(&self) -> ToolType {
            ToolType::WebSearch
        }
        fn validate(&self, _params: &WebSearchToolParam) -> Result<(), ToolError> {
            Ok(())
        }
        fn normalize(&self, _params: &WebSearchToolParam) -> Vec<FunctionTool> {
            Vec::new()
        }
    }

    impl GatewayExecutor for SlowExecutor {
        type ExecutionParams = WebSearchToolParam;

        fn started_output(&self, call: &FunctionToolCall, _params: &WebSearchToolParam) -> Option<OutputItem> {
            web_search::started_output_item(call)
        }

        fn public_output(
            &self,
            call: &FunctionToolCall,
            output: &ToolOutput,
            status: GatewayCallStatus,
            _params: &WebSearchToolParam,
        ) -> Option<OutputItem> {
            web_search::output_item(call, output, status.into())
        }

        fn execute(
            &self,
            call_id: &str,
            _tool_name: &str,
            _arguments: &str,
            _params: &WebSearchToolParam,
        ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + '_>> {
            let call_id = call_id.to_owned();
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Ok(ToolOutput::success(call_id, "unreachable"))
            })
        }

        fn supports_parallel_execution(&self) -> bool {
            true
        }
    }

    struct SizedOutputExecutor {
        bytes: usize,
    }

    impl ToolHandler for SizedOutputExecutor {
        type ToolParams = WebSearchToolParam;

        fn tool_type(&self) -> ToolType {
            ToolType::WebSearch
        }

        fn validate(&self, _params: &WebSearchToolParam) -> Result<(), ToolError> {
            Ok(())
        }

        fn normalize(&self, _params: &WebSearchToolParam) -> Vec<FunctionTool> {
            Vec::new()
        }
    }

    impl GatewayExecutor for SizedOutputExecutor {
        type ExecutionParams = WebSearchToolParam;

        fn started_output(&self, call: &FunctionToolCall, _params: &WebSearchToolParam) -> Option<OutputItem> {
            web_search::started_output_item(call)
        }

        fn public_output(
            &self,
            call: &FunctionToolCall,
            output: &ToolOutput,
            status: GatewayCallStatus,
            _params: &WebSearchToolParam,
        ) -> Option<OutputItem> {
            web_search::output_item(call, output, status.into())
        }

        fn execute(
            &self,
            call_id: &str,
            _tool_name: &str,
            _arguments: &str,
            _params: &WebSearchToolParam,
        ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + '_>> {
            let call_id = call_id.to_owned();
            let bytes = self.bytes;
            Box::pin(async move { Ok(ToolOutput::success(call_id, "x".repeat(bytes))) })
        }

        fn supports_parallel_execution(&self) -> bool {
            true
        }
    }

    struct SizedErrorExecutor {
        message: String,
    }

    impl ToolHandler for SizedErrorExecutor {
        type ToolParams = WebSearchToolParam;

        fn tool_type(&self) -> ToolType {
            ToolType::WebSearch
        }

        fn validate(&self, _params: &WebSearchToolParam) -> Result<(), ToolError> {
            Ok(())
        }

        fn normalize(&self, _params: &WebSearchToolParam) -> Vec<FunctionTool> {
            Vec::new()
        }
    }

    impl GatewayExecutor for SizedErrorExecutor {
        type ExecutionParams = WebSearchToolParam;

        fn started_output(&self, call: &FunctionToolCall, _params: &WebSearchToolParam) -> Option<OutputItem> {
            web_search::started_output_item(call)
        }

        fn public_output(
            &self,
            call: &FunctionToolCall,
            output: &ToolOutput,
            status: GatewayCallStatus,
            _params: &WebSearchToolParam,
        ) -> Option<OutputItem> {
            web_search::output_item(call, output, status.into())
        }

        fn execute(
            &self,
            _call_id: &str,
            _tool_name: &str,
            _arguments: &str,
            _params: &WebSearchToolParam,
        ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + '_>> {
            let message = self.message.clone();
            Box::pin(async move { Err(ToolError::Execution(message)) })
        }

        fn supports_parallel_execution(&self) -> bool {
            true
        }
    }

    struct DrainTrackingExecutor {
        slow_call_finished: Arc<AtomicBool>,
    }

    impl ToolHandler for DrainTrackingExecutor {
        type ToolParams = WebSearchToolParam;

        fn tool_type(&self) -> ToolType {
            ToolType::WebSearch
        }

        fn validate(&self, _params: &WebSearchToolParam) -> Result<(), ToolError> {
            Ok(())
        }

        fn normalize(&self, _params: &WebSearchToolParam) -> Vec<FunctionTool> {
            Vec::new()
        }
    }

    impl GatewayExecutor for DrainTrackingExecutor {
        type ExecutionParams = WebSearchToolParam;

        fn started_output(&self, call: &FunctionToolCall, _params: &WebSearchToolParam) -> Option<OutputItem> {
            web_search::started_output_item(call)
        }

        fn public_output(
            &self,
            call: &FunctionToolCall,
            output: &ToolOutput,
            status: GatewayCallStatus,
            _params: &WebSearchToolParam,
        ) -> Option<OutputItem> {
            web_search::output_item(call, output, status.into())
        }

        fn execute(
            &self,
            call_id: &str,
            _tool_name: &str,
            _arguments: &str,
            _params: &WebSearchToolParam,
        ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + '_>> {
            let call_id = call_id.to_owned();
            let slow_call_finished = Arc::clone(&self.slow_call_finished);
            Box::pin(async move {
                let output = if call_id == "call_fail" {
                    "x".repeat(crate::tool::handler::MAX_GATEWAY_TOOL_OUTPUT_BYTES + 1)
                } else {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    slow_call_finished.store(true, Ordering::SeqCst);
                    "ok".to_owned()
                };
                Ok(ToolOutput::success(call_id, output))
            })
        }

        fn supports_parallel_execution(&self) -> bool {
            true
        }
    }

    struct MaterializationProbeExecutor {
        active: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
        entered: mpsc::Sender<()>,
        release: Arc<Semaphore>,
    }

    impl ToolHandler for MaterializationProbeExecutor {
        type ToolParams = WebSearchToolParam;

        fn tool_type(&self) -> ToolType {
            ToolType::WebSearch
        }

        fn validate(&self, _params: &WebSearchToolParam) -> Result<(), ToolError> {
            Ok(())
        }

        fn normalize(&self, _params: &WebSearchToolParam) -> Vec<FunctionTool> {
            Vec::new()
        }
    }

    impl GatewayExecutor for MaterializationProbeExecutor {
        type ExecutionParams = WebSearchToolParam;

        fn started_output(&self, call: &FunctionToolCall, _params: &WebSearchToolParam) -> Option<OutputItem> {
            web_search::started_output_item(call)
        }

        fn public_output(
            &self,
            call: &FunctionToolCall,
            output: &ToolOutput,
            status: GatewayCallStatus,
            _params: &WebSearchToolParam,
        ) -> Option<OutputItem> {
            web_search::output_item(call, output, status.into())
        }

        fn execute(
            &self,
            call_id: &str,
            _tool_name: &str,
            _arguments: &str,
            _params: &WebSearchToolParam,
        ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + '_>> {
            let call_id = call_id.to_owned();
            let active = Arc::clone(&self.active);
            let peak = Arc::clone(&self.peak);
            let entered = self.entered.clone();
            let release = Arc::clone(&self.release);
            Box::pin(async move {
                let active_now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(active_now, Ordering::SeqCst);
                entered
                    .send(())
                    .await
                    .map_err(|error| ToolError::Execution(format!("materialization probe receiver closed: {error}")))?;
                let permit = release
                    .acquire()
                    .await
                    .map_err(|error| ToolError::Execution(format!("materialization probe closed: {error}")))?;
                permit.forget();
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(ToolOutput::success(call_id, "ok"))
            })
        }

        fn supports_parallel_execution(&self) -> bool {
            true
        }
    }

    fn web_search_call(call_id: &str) -> FunctionToolCall {
        FunctionToolCall {
            async_execution: false,
            agent: None,
            id: format!("fc_{call_id}"),
            call_id: call_id.to_owned(),
            name: "web_search".to_owned(),
            arguments: "{}".to_owned(),
            status: crate::types::event::MessageStatus::Completed,
            namespace: None,
        }
    }

    /// The gateway's own error output is a failure output: the status is the
    /// signal, not the `{"error": ...}` shape of the text.
    #[test]
    fn an_execution_error_is_a_failure_output() {
        let output = super::execution_error_output(&web_search_call("call_1"), "boom").expect("serializable");
        assert_eq!(output.call_id, "call_1");
        assert_eq!(output.output, r#"{"error":"boom"}"#);
        assert!(output.is_failure());
    }

    #[tokio::test]
    async fn hung_gateway_call_times_out_into_error_output() {
        let web_search: ResponsesTool =
            serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).expect("web_search tool param");
        let mut executors = GatewayExecutors::default();
        executors.insert(Arc::new(SlowExecutor));
        let mut tools = [ToolDeclaration::from(web_search)];
        let registry = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect("registry builds");

        // 1ms budget vs a 50ms tool → the timeout fires. Must return (not hang):
        // the stuck call becomes an error output the loop can feed back.
        let output_items = [OutputItem::FunctionCall(web_search_call("call_hang"))];
        let scheduler = GatewayScheduler::plan_with_timeout(
            &output_items,
            &registry,
            0,
            GatewaySchedulerPolicy::default(),
            Duration::from_millis(1),
            &mut BuiltInToolCallBudget::new(None),
        );
        let result = run_round(
            &scheduler,
            &ExecutorResponseBudget::with_limit(DEFAULT_MAX_RETAINED_RESPONSE_BYTES),
        )
        .await
        .expect("timeout is isolated as an error output, not a dispatch failure")
        .remove(0);

        assert_eq!(result.item_index, 0);
        // A failed web_search still yields a public web_search_call item.
        assert!(matches!(result.public_output, Some(OutputItem::WebSearchCall(_))));
        // The fed-back tool output is an error JSON mentioning the timeout.
        let InputItem::FunctionCallOutput(msg) = &result.input[0] else {
            panic!("expected a function_call_output");
        };
        let body = serde_json::to_string(msg).expect("serialize output");
        assert!(
            body.contains("timed out"),
            "error output should mention the timeout: {body}"
        );
    }

    #[tokio::test]
    async fn gateway_call_without_configured_provider_becomes_error_output() {
        // Declare web_search but build the registry with NO provider for it —
        // `web_search_handler()` falls back to `WebSearchHandler::spec_only()`,
        // so the entry still has a real handler (public_output/started_output
        // work normally) but `execute()` fails. This must surface an error
        // output, not fail the whole request.
        let web_search: ResponsesTool =
            serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).expect("web_search tool param");
        let mut tools = [ToolDeclaration::from(web_search)];
        let mut executors = GatewayExecutors::default();
        let registry = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect("registry builds");

        let output_items = [OutputItem::FunctionCall(web_search_call("call_no_handler"))];
        let scheduler = GatewayScheduler::plan_with_timeout(
            &output_items,
            &registry,
            0,
            GatewaySchedulerPolicy::default(),
            Duration::ZERO,
            &mut BuiltInToolCallBudget::new(None),
        );
        let result = run_round(
            &scheduler,
            &ExecutorResponseBudget::with_limit(DEFAULT_MAX_RETAINED_RESPONSE_BYTES),
        )
        .await
        .expect("a missing provider is isolated as an error output, not a dispatch failure")
        .remove(0);

        assert_eq!(result.item_index, 0);
        assert!(matches!(result.public_output, Some(OutputItem::WebSearchCall(_))));
        let InputItem::FunctionCallOutput(msg) = &result.input[0] else {
            panic!("expected a function_call_output");
        };
        let body = serde_json::to_string(msg).expect("serialize output");
        assert!(
            body.contains("spec-only handler cannot execute tools"),
            "error output should mention the missing provider: {body}"
        );
    }

    #[tokio::test]
    async fn gateway_results_share_one_aggregate_response_budget() {
        let web_search: ResponsesTool =
            serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).expect("web_search tool param");
        let mut executors = GatewayExecutors::default();
        executors.insert(Arc::new(SizedOutputExecutor { bytes: 250 * 1024 + 1 }));
        let mut tools = [ToolDeclaration::from(web_search)];
        let registry = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect("registry builds");
        let output_items = [
            OutputItem::FunctionCall(web_search_call("call_a")),
            OutputItem::FunctionCall(web_search_call("call_b")),
        ];
        let scheduler = GatewayScheduler::plan_with_budget(
            &output_items,
            &registry,
            0,
            GatewaySchedulerPolicy::default(),
            &mut BuiltInToolCallBudget::new(None),
        );
        let response_budget = ExecutorResponseBudget::with_limit(500 * 1024);

        let error = run_round(&scheduler, &response_budget)
            .await
            .err()
            .expect("aggregate gateway output must be bounded");
        assert!(error.to_string().contains("executor response budget exceeded"));
    }

    #[tokio::test]
    async fn gateway_scheduler_bounds_the_materialized_error_output() {
        let web_search: ResponsesTool =
            serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).expect("web_search tool param");
        let mut executors = GatewayExecutors::default();
        executors.insert(Arc::new(SizedErrorExecutor {
            message: "\"".repeat(crate::tool::handler::MAX_GATEWAY_TOOL_OUTPUT_BYTES / 2 + 1),
        }));
        let mut tools = [ToolDeclaration::from(web_search)];
        let registry = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect("registry builds");
        let output_items = [OutputItem::FunctionCall(web_search_call("call_escaped_error"))];
        let scheduler = GatewayScheduler::plan_with_budget(
            &output_items,
            &registry,
            0,
            GatewaySchedulerPolicy::default(),
            &mut BuiltInToolCallBudget::new(None),
        );

        let error = run_round(
            &scheduler,
            &ExecutorResponseBudget::with_limit(DEFAULT_MAX_RETAINED_RESPONSE_BYTES),
        )
        .await
        .err()
        .expect("materialized gateway error output must be bounded");

        assert!(error.to_string().contains("gateway tool output exceeded"));
    }

    #[tokio::test]
    async fn gateway_scheduler_drains_started_calls_before_returning_an_error() {
        let slow_call_finished = Arc::new(AtomicBool::new(false));
        let web_search: ResponsesTool =
            serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).expect("web_search tool param");
        let mut executors = GatewayExecutors::default();
        executors.insert(Arc::new(DrainTrackingExecutor {
            slow_call_finished: Arc::clone(&slow_call_finished),
        }));
        let mut tools = [ToolDeclaration::from(web_search)];
        let registry = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect("registry builds");
        let output_items = [
            OutputItem::FunctionCall(web_search_call("call_fail")),
            OutputItem::FunctionCall(web_search_call("call_slow")),
        ];
        let scheduler = GatewayScheduler::plan_with_budget(
            &output_items,
            &registry,
            0,
            GatewaySchedulerPolicy::default(),
            &mut BuiltInToolCallBudget::new(None),
        );

        let error = run_round(
            &scheduler,
            &ExecutorResponseBudget::with_limit(DEFAULT_MAX_RETAINED_RESPONSE_BYTES),
        )
        .await
        .err()
        .expect("oversized output must fail");

        assert!(error.to_string().contains("gateway tool output exceeded"));
        assert!(
            slow_call_finished.load(Ordering::SeqCst),
            "a peer call started in the same batch must be drained before the scheduler returns"
        );
    }

    #[tokio::test]
    async fn streamed_round_drains_started_calls_before_returning_an_error() {
        let slow_call_finished = Arc::new(AtomicBool::new(false));
        let web_search: ResponsesTool =
            serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).expect("web_search tool param");
        let mut executors = GatewayExecutors::default();
        executors.insert(Arc::new(DrainTrackingExecutor {
            slow_call_finished: Arc::clone(&slow_call_finished),
        }));
        let mut tools = [ToolDeclaration::from(web_search)];
        let registry = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect("registry builds");
        let output_items = [
            OutputItem::FunctionCall(web_search_call("call_fail")),
            OutputItem::FunctionCall(web_search_call("call_slow")),
        ];
        let scheduler = GatewayScheduler::plan_with_budget(
            &output_items,
            &registry,
            0,
            GatewaySchedulerPolicy::default(),
            &mut BuiltInToolCallBudget::new(None),
        );
        let (sender, _receiver) = mpsc::channel(32);
        let mut relay = StreamRelay::client(sender, RelayLimits::default());

        let Err(error) = super::emit_calls_in_order(
            &scheduler,
            &ExecutorResponseBudget::with_limit(DEFAULT_MAX_RETAINED_RESPONSE_BYTES),
            &mut relay,
        )
        .await
        else {
            panic!("oversized output must fail");
        };

        assert!(error.to_string().contains("gateway tool output exceeded"));
        assert!(
            slow_call_finished.load(Ordering::SeqCst),
            "a peer call started in the same batch must be drained before the round returns"
        );
    }

    /// Finishes call `call_<n>` after `n` × 30 ms and counts it.
    struct StaggeredExecutor {
        finished: Arc<AtomicUsize>,
    }

    impl ToolHandler for StaggeredExecutor {
        type ToolParams = WebSearchToolParam;

        fn tool_type(&self) -> ToolType {
            ToolType::WebSearch
        }

        fn validate(&self, _params: &WebSearchToolParam) -> Result<(), ToolError> {
            Ok(())
        }

        fn normalize(&self, _params: &WebSearchToolParam) -> Vec<FunctionTool> {
            Vec::new()
        }
    }

    impl GatewayExecutor for StaggeredExecutor {
        type ExecutionParams = WebSearchToolParam;

        fn started_output(&self, call: &FunctionToolCall, _params: &WebSearchToolParam) -> Option<OutputItem> {
            web_search::started_output_item(call)
        }

        fn public_output(
            &self,
            call: &FunctionToolCall,
            output: &ToolOutput,
            status: GatewayCallStatus,
            _params: &WebSearchToolParam,
        ) -> Option<OutputItem> {
            web_search::output_item(call, output, status.into())
        }

        fn execute(
            &self,
            call_id: &str,
            _tool_name: &str,
            _arguments: &str,
            _params: &WebSearchToolParam,
        ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + '_>> {
            let call_id = call_id.to_owned();
            let finished = Arc::clone(&self.finished);
            Box::pin(async move {
                let order: u64 = call_id.trim_start_matches("call_").parse().expect("numbered call");
                tokio::time::sleep(Duration::from_millis(order * 30)).await;
                finished.fetch_add(1, Ordering::SeqCst);
                Ok(ToolOutput::success(call_id, "ok".to_owned()))
            })
        }
    }

    #[tokio::test]
    async fn calls_keep_running_while_their_emission_is_blocked() {
        let finished = Arc::new(AtomicUsize::new(0));
        let web_search: ResponsesTool =
            serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).expect("web_search tool param");
        let mut executors = GatewayExecutors::default();
        executors.insert(Arc::new(StaggeredExecutor {
            finished: Arc::clone(&finished),
        }));
        let mut tools = [ToolDeclaration::from(web_search)];
        let registry = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect("registry builds");
        let output_items: Vec<_> = (1..=3)
            .map(|order| OutputItem::FunctionCall(web_search_call(&format!("call_{order}"))))
            .collect();
        let scheduler = GatewayScheduler::plan_with_budget(
            &output_items,
            &registry,
            0,
            GatewaySchedulerPolicy::default(),
            &mut BuiltInToolCallBudget::new(None),
        );
        let budget = ExecutorResponseBudget::with_limit(DEFAULT_MAX_RETAINED_RESPONSE_BYTES);

        // The emitter takes the first result, then stalls as a client that stopped reading would.
        let stalled = tokio::time::timeout(
            Duration::from_millis(500),
            drive_in_order(&scheduler, &budget, async |ordered| {
                ordered.recv().await;
                future::pending::<ExecutorResult<()>>().await
            }),
        )
        .await;

        assert!(stalled.is_err(), "the emitter never finishes");
        assert_eq!(
            finished.load(Ordering::SeqCst),
            3,
            "every call finished while emission was blocked"
        );
    }

    #[tokio::test]
    async fn cloned_gateway_policies_share_the_materialization_limit() {
        const CALLS_PER_SCHEDULER: usize = MAX_CONCURRENT_MATERIALIZATIONS / 2 + 1;
        const TOTAL_CALLS: usize = CALLS_PER_SCHEDULER * 2;

        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Semaphore::new(0));
        let (entered_tx, mut entered_rx) = mpsc::channel(TOTAL_CALLS);
        let web_search: ResponsesTool =
            serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).expect("web_search tool param");
        let mut executors = GatewayExecutors::default();
        executors.insert(Arc::new(MaterializationProbeExecutor {
            active: Arc::clone(&active),
            peak: Arc::clone(&peak),
            entered: entered_tx,
            release: Arc::clone(&release),
        }));
        let mut tools = [ToolDeclaration::from(web_search)];
        let registry = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect("registry builds");
        let first_items = (0..CALLS_PER_SCHEDULER)
            .map(|index| OutputItem::FunctionCall(web_search_call(&format!("first_{index}"))))
            .collect::<Vec<_>>();
        let second_items = (0..CALLS_PER_SCHEDULER)
            .map(|index| OutputItem::FunctionCall(web_search_call(&format!("second_{index}"))))
            .collect::<Vec<_>>();
        let policy = GatewaySchedulerPolicy::new(NonZeroUsize::new(TOTAL_CALLS).expect("nonzero call count"));
        let first = GatewayScheduler::plan_with_budget(
            &first_items,
            &registry,
            0,
            policy.clone(),
            &mut BuiltInToolCallBudget::new(None),
        );
        let second = GatewayScheduler::plan_with_budget(
            &second_items,
            &registry,
            0,
            policy,
            &mut BuiltInToolCallBudget::new(None),
        );

        let first_task = tokio::spawn(async move {
            run_round(
                &first,
                &ExecutorResponseBudget::with_limit(DEFAULT_MAX_RETAINED_RESPONSE_BYTES),
            )
            .await
        });
        let second_task = tokio::spawn(async move {
            run_round(
                &second,
                &ExecutorResponseBudget::with_limit(DEFAULT_MAX_RETAINED_RESPONSE_BYTES),
            )
            .await
        });

        for _ in 0..MAX_CONCURRENT_MATERIALIZATIONS {
            tokio::time::timeout(Duration::from_secs(1), entered_rx.recv())
                .await
                .expect("the shared materialization window should fill")
                .expect("probe sender should remain open");
        }
        assert_eq!(peak.load(Ordering::SeqCst), MAX_CONCURRENT_MATERIALIZATIONS);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), entered_rx.recv())
                .await
                .is_err(),
            "materialization started beyond the shared limit of {MAX_CONCURRENT_MATERIALIZATIONS}"
        );

        release.add_permits(TOTAL_CALLS);
        let first_results = first_task
            .await
            .expect("first scheduler should not panic")
            .expect("first scheduler");
        let second_results = second_task
            .await
            .expect("second scheduler should not panic")
            .expect("second scheduler");

        assert_eq!(first_results.len() + second_results.len(), TOTAL_CALLS);
        assert_eq!(peak.load(Ordering::SeqCst), MAX_CONCURRENT_MATERIALIZATIONS);
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn scheduler_retains_event_slot_for_failed_file_search() {
        let file_search: ResponsesTool = serde_json::from_value(serde_json::json!({
            "type": "file_search", "vector_store_ids": ["vs_1"]
        }))
        .expect("file_search tool param");
        let web_search: ResponsesTool =
            serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).expect("web_search tool param");
        let mut tools = [ToolDeclaration::from(file_search), ToolDeclaration::from(web_search)];
        let mut executors = GatewayExecutors::default();
        let registry = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect("registry builds");

        let mut file_search_call = web_search_call("call_file");
        file_search_call.name = "file_search".to_owned();
        file_search_call.arguments = r#"{"queries":["policy"]}"#.to_owned();
        let mut search_call = web_search_call("call_web");
        search_call.arguments = r#"{"query":"weather"}"#.to_owned();
        let output_items = [
            OutputItem::FunctionCall(file_search_call),
            OutputItem::FunctionCall(search_call),
        ];
        let scheduler = GatewayScheduler::plan_with_budget(
            &output_items,
            &registry,
            7,
            GatewaySchedulerPolicy::default(),
            &mut BuiltInToolCallBudget::new(None),
        );

        {
            let plans = scheduler.event_plans().collect::<Vec<_>>();
            assert_eq!(plans.len(), 2, "every gateway-owned call needs one scheduled slot");
            assert_eq!(plans[0].output_index, 7);
            assert!(matches!(plans[0].started_output, Some(OutputItem::FileSearchCall(_))));
            assert_eq!(plans[1].output_index, 8);
            assert!(matches!(plans[1].started_output, Some(OutputItem::WebSearchCall(_))));
        }

        let results = run_round(
            &scheduler,
            &ExecutorResponseBudget::with_limit(DEFAULT_MAX_RETAINED_RESPONSE_BYTES),
        )
        .await
        .expect("all scheduled slots complete");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].item_index, 0);
        assert!(matches!(results[0].public_output, Some(OutputItem::FileSearchCall(_))));
        assert_eq!(results[1].item_index, 1);
        assert!(matches!(results[1].public_output, Some(OutputItem::WebSearchCall(_))));

        let (sender, mut receiver) = mpsc::channel(32);
        let mut relay = StreamRelay::client(sender, RelayLimits::default());
        super::emit_gateway_start_events(scheduler.event_plans(), &mut relay)
            .await
            .expect("start events");
        super::emit_gateway_completed_events(&results, scheduler.event_plans(), &mut relay)
            .await
            .expect("completed events");

        let events = iter::from_fn(|| receiver.try_recv().ok().map(StreamEvent::into_frame))
            .map(|event| parse_named_sse_event(&event.content))
            .collect::<Vec<_>>();
        assert!(!events.is_empty());
        assert!(
            events
                .iter()
                .all(|event| event["output_index"] == 7 || event["output_index"] == 8)
        );
        assert!(events.iter().all(|event| {
            event["item"]["type"]
                .as_str()
                .is_none_or(|type_| type_ == "file_search_call" || type_ == "web_search_call")
        }));
    }

    /// Proves that a handler which opts into same-tool parallel execution really
    /// overlaps calls under the global window. Four 50ms calls sequentially would
    /// take ~200ms; with the default window of five they should finish near one slot.
    #[tokio::test]
    async fn gateway_scheduler_overlaps_parallel_safe_same_tool_calls() {
        let web_search: ResponsesTool =
            serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).expect("web_search tool param");
        let mut executors = GatewayExecutors::default();
        executors.insert(Arc::new(SlowExecutor));
        let mut tools = [ToolDeclaration::from(web_search)];
        let registry = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect("registry builds");

        let output_items: Vec<OutputItem> = ["call_a", "call_b", "call_c", "call_d"]
            .into_iter()
            .map(|call_id| OutputItem::FunctionCall(web_search_call(call_id)))
            .collect();

        let started = Instant::now();
        let scheduler = GatewayScheduler::plan_with_budget(
            &output_items,
            &registry,
            0,
            GatewaySchedulerPolicy::default(),
            &mut BuiltInToolCallBudget::new(None),
        );
        let results = run_round(
            &scheduler,
            &ExecutorResponseBudget::with_limit(DEFAULT_MAX_RETAINED_RESPONSE_BYTES),
        )
        .await
        .expect("all calls execute");
        let elapsed = started.elapsed();

        assert_eq!(results.len(), 4);
        // Well under the ~200ms four sequential 50ms calls would take, and close to
        // one 50ms slot -- proves the calls actually overlapped in wall-clock time.
        assert!(
            elapsed < Duration::from_millis(150),
            "four concurrent 50ms calls took {elapsed:?}, expected well under 150ms"
        );
        // The scheduler restores original item order regardless of completion order.
        assert_eq!(
            results.iter().map(|result| result.item_index).collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
    }

    #[tokio::test]
    async fn gateway_scheduler_policy_bounds_parallel_safe_calls() {
        let web_search: ResponsesTool =
            serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).expect("web_search tool param");
        let mut executors = GatewayExecutors::default();
        executors.insert(Arc::new(SlowExecutor));
        let mut tools = [ToolDeclaration::from(web_search)];
        let registry = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect("registry builds");
        let output_items = ["call_a", "call_b", "call_c", "call_d"]
            .into_iter()
            .map(|call_id| OutputItem::FunctionCall(web_search_call(call_id)))
            .collect::<Vec<_>>();
        let policy = GatewaySchedulerPolicy::new(NonZeroUsize::MIN);

        let started = Instant::now();
        let scheduler = GatewayScheduler::plan_with_budget(
            &output_items,
            &registry,
            0,
            policy,
            &mut BuiltInToolCallBudget::new(None),
        );
        let results = run_round(
            &scheduler,
            &ExecutorResponseBudget::with_limit(DEFAULT_MAX_RETAINED_RESPONSE_BYTES),
        )
        .await
        .expect("all calls execute");
        let elapsed = started.elapsed();

        assert_eq!(results.len(), 4);
        assert!(
            elapsed >= Duration::from_millis(180),
            "a one-call scheduler window completed four 50ms calls in {elapsed:?}"
        );
    }

    /// A handler that inherits the conservative `false` default serializes calls
    /// to its own tool name. This does not prevent different tool names from
    /// overlapping elsewhere in the same round.
    struct ExclusiveSlowExecutor;

    impl ToolHandler for ExclusiveSlowExecutor {
        type ToolParams = WebSearchToolParam;

        fn tool_type(&self) -> ToolType {
            ToolType::WebSearch
        }
        fn validate(&self, _params: &WebSearchToolParam) -> Result<(), ToolError> {
            Ok(())
        }
        fn normalize(&self, _params: &WebSearchToolParam) -> Vec<FunctionTool> {
            Vec::new()
        }
    }

    impl GatewayExecutor for ExclusiveSlowExecutor {
        type ExecutionParams = WebSearchToolParam;

        fn started_output(&self, call: &FunctionToolCall, _params: &WebSearchToolParam) -> Option<OutputItem> {
            web_search::started_output_item(call)
        }

        fn public_output(
            &self,
            call: &FunctionToolCall,
            output: &ToolOutput,
            status: GatewayCallStatus,
            _params: &WebSearchToolParam,
        ) -> Option<OutputItem> {
            web_search::output_item(call, output, status.into())
        }

        fn execute(
            &self,
            call_id: &str,
            _tool_name: &str,
            _arguments: &str,
            _params: &WebSearchToolParam,
        ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + '_>> {
            let call_id = call_id.to_owned();
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Ok(ToolOutput::success(call_id, "unreachable"))
            })
        }
    }

    #[tokio::test]
    async fn gateway_scheduler_serializes_non_parallel_safe_same_tool_calls() {
        let web_search: ResponsesTool =
            serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).expect("web_search tool param");
        let mut executors = GatewayExecutors::default();
        executors.insert(Arc::new(ExclusiveSlowExecutor));
        let mut tools = [ToolDeclaration::from(web_search)];
        let registry = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect("registry builds");

        let output_items: Vec<OutputItem> = ["call_a", "call_b", "call_c", "call_d"]
            .into_iter()
            .map(|call_id| OutputItem::FunctionCall(web_search_call(call_id)))
            .collect();

        let started = Instant::now();
        let scheduler = GatewayScheduler::plan_with_budget(
            &output_items,
            &registry,
            0,
            GatewaySchedulerPolicy::default(),
            &mut BuiltInToolCallBudget::new(None),
        );
        let results = run_round(
            &scheduler,
            &ExecutorResponseBudget::with_limit(DEFAULT_MAX_RETAINED_RESPONSE_BYTES),
        )
        .await
        .expect("all calls execute");
        let elapsed = started.elapsed();

        assert_eq!(results.len(), 4);
        // Four 50ms calls run sequentially (one at a time) should take close to
        // 200ms -- well above what four *concurrent* 50ms calls would take.
        assert!(
            elapsed >= Duration::from_millis(180),
            "four exclusive 50ms calls took {elapsed:?}, expected close to 200ms"
        );
    }

    struct SchedulingProbeExecutor {
        blocked_call_id: &'static str,
        observed_call_id: &'static str,
        blocked_started: Arc<Notify>,
        observed_started: Arc<Notify>,
        release_blocked: Arc<Notify>,
        supports_parallel_execution: bool,
    }

    impl ToolHandler for SchedulingProbeExecutor {
        type ToolParams = WebSearchToolParam;

        fn tool_type(&self) -> ToolType {
            ToolType::WebSearch
        }

        fn validate(&self, _params: &WebSearchToolParam) -> Result<(), ToolError> {
            Ok(())
        }

        fn normalize(&self, _params: &WebSearchToolParam) -> Vec<FunctionTool> {
            Vec::new()
        }
    }

    impl GatewayExecutor for SchedulingProbeExecutor {
        type ExecutionParams = WebSearchToolParam;

        fn started_output(&self, call: &FunctionToolCall, _params: &WebSearchToolParam) -> Option<OutputItem> {
            web_search::started_output_item(call)
        }

        fn public_output(
            &self,
            call: &FunctionToolCall,
            output: &ToolOutput,
            status: GatewayCallStatus,
            _params: &WebSearchToolParam,
        ) -> Option<OutputItem> {
            web_search::output_item(call, output, status.into())
        }

        fn execute(
            &self,
            call_id: &str,
            _tool_name: &str,
            _arguments: &str,
            _params: &WebSearchToolParam,
        ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + '_>> {
            let call_id = call_id.to_owned();
            let blocked_started = Arc::clone(&self.blocked_started);
            let observed_started = Arc::clone(&self.observed_started);
            let release_blocked = Arc::clone(&self.release_blocked);
            Box::pin(async move {
                if call_id == self.blocked_call_id {
                    blocked_started.notify_one();
                    release_blocked.notified().await;
                } else if call_id == self.observed_call_id {
                    observed_started.notify_one();
                }
                Ok(ToolOutput::success(call_id, "completed"))
            })
        }

        fn supports_parallel_execution(&self) -> bool {
            self.supports_parallel_execution
        }
    }

    fn scheduler_test_params() -> WebSearchToolParam {
        serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).expect("web_search tool param")
    }

    fn gateway_call_plan(item_index: usize, call_id: &str, name: &str, binding: GatewayBinding) -> GatewayCallPlan {
        let mut call = web_search_call(call_id);
        call.name = name.to_owned();
        GatewayCallPlan {
            tool_type: crate::tool::ToolType::WebSearch,
            item_index,
            events: GatewayEventPlan {
                follow_up_output: None,
                output_index: u32::try_from(item_index).expect("test item index fits in u32"),
                started_output: None,
                completed_output: None,
                arguments: Some(call.arguments.clone()),
            },
            call,
            execution: GatewayExecutionPlan::Bound(binding),
            refused: None,
            planned_result: None,
        }
    }

    #[tokio::test]
    async fn gateway_scheduler_keeps_same_tool_waiter_outside_global_execution_window() {
        let blocked_started = Arc::new(Notify::new());
        let unrelated_started = Arc::new(Notify::new());
        let release_blocked = Arc::new(Notify::new());
        let executor = Arc::new(SchedulingProbeExecutor {
            blocked_call_id: "call_a1",
            observed_call_id: "call_b",
            blocked_started: Arc::clone(&blocked_started),
            observed_started: Arc::clone(&unrelated_started),
            release_blocked: Arc::clone(&release_blocked),
            supports_parallel_execution: false,
        });
        let binding_a = GatewayBinding::new(Arc::clone(&executor), scheduler_test_params());
        let binding_b = GatewayBinding::new(executor, scheduler_test_params());
        let calls = vec![
            gateway_call_plan(0, "call_a1", "tool_a", binding_a.clone()),
            gateway_call_plan(1, "call_a2", "tool_a", binding_a),
            gateway_call_plan(2, "call_b", "tool_b", binding_b),
        ];
        let scheduler = GatewayScheduler {
            calls,
            omitted_items: Vec::new(),
            expanded_items: Vec::new(),
            policy: GatewaySchedulerPolicy::new(NonZeroUsize::new(2).expect("nonzero test limit")),
            timeout: Duration::ZERO,
            metrics: None,
        };

        let execution = tokio::spawn(async move {
            run_round(
                &scheduler,
                &ExecutorResponseBudget::with_limit(DEFAULT_MAX_RETAINED_RESPONSE_BYTES),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(1), blocked_started.notified())
            .await
            .expect("first same-tool call starts");
        tokio::time::timeout(Duration::from_secs(1), unrelated_started.notified())
            .await
            .expect("unrelated call starts while the same-tool waiter remains queued");
        release_blocked.notify_one();

        let results = execution
            .await
            .expect("scheduler task joins")
            .expect("scheduler succeeds");
        assert_eq!(
            results.iter().map(|result| result.item_index).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    /// A hosted search is answered when it is planned: it takes no execution permit and never reaches its executor,
    /// which here would block forever, with no permit left to take.
    #[tokio::test]
    async fn a_planned_call_is_recorded_without_a_permit_or_execution() {
        let executor = Arc::new(SchedulingProbeExecutor {
            blocked_call_id: "call_s",
            observed_call_id: "call_unused",
            blocked_started: Arc::new(Notify::new()),
            observed_started: Arc::new(Notify::new()),
            release_blocked: Arc::new(Notify::new()),
            supports_parallel_execution: true,
        });
        let mut plan = gateway_call_plan(
            0,
            "call_s",
            "tool_search",
            GatewayBinding::new(executor, scheduler_test_params()),
        );
        let planned = PlannedResult::search_pair(
            serde_json::from_value(
                serde_json::json!({"type": "tool_search_call", "id": "tsc_s", "call_id": null,
                "execution": "server", "arguments": {"paths": ["f"]}, "status": "in_progress"}),
            )
            .expect("public call"),
            serde_json::from_value(
                serde_json::json!({"type": "tool_search_output", "id": "tso_s", "call_id": null,
                "execution": "server", "status": "completed", "tools": []}),
            )
            .expect("public output"),
        );
        plan.events.follow_up_output = Some(planned.follow_up_output());
        plan.planned_result = Some(planned);
        let scheduler = GatewayScheduler {
            calls: vec![plan],
            omitted_items: Vec::new(),
            expanded_items: vec![0],
            policy: GatewaySchedulerPolicy::new(NonZeroUsize::new(1).expect("nonzero test limit")),
            timeout: Duration::ZERO,
            metrics: None,
        };
        let no_permits = Semaphore::new(0);
        let budget = ExecutorResponseBudget::with_limit(DEFAULT_MAX_RETAINED_RESPONSE_BYTES);
        let result = tokio::time::timeout(Duration::from_secs(1), async {
            scheduler.results_in_order(&no_permits, &budget).next().await
        })
        .await
        .expect("a planned call needs no permit")
        .expect("one result")
        .expect("recorded");
        let input = serde_json::to_value(&result.input).expect("input items");
        assert_eq!(input[0]["type"], "tool_search_call");
        assert_eq!(input[0]["status"], "completed");
        assert_eq!(input[1]["type"], "tool_search_output");
        assert!(matches!(result.public_output, Some(OutputItem::ToolSearchCall(_))));
        assert!(matches!(result.follow_up_output, Some(OutputItem::ToolSearchOutput(_))));
    }

    #[tokio::test]
    async fn gateway_scheduler_refills_execution_window_before_earlier_call_finishes() {
        let blocked_started = Arc::new(Notify::new());
        let refilled_call_started = Arc::new(Notify::new());
        let release_blocked = Arc::new(Notify::new());
        let executor = Arc::new(SchedulingProbeExecutor {
            blocked_call_id: "call_a",
            observed_call_id: "call_c",
            blocked_started: Arc::clone(&blocked_started),
            observed_started: Arc::clone(&refilled_call_started),
            release_blocked: Arc::clone(&release_blocked),
            supports_parallel_execution: true,
        });
        let binding = GatewayBinding::new(executor, scheduler_test_params());
        let calls = vec![
            gateway_call_plan(0, "call_a", "tool", binding.clone()),
            gateway_call_plan(1, "call_b", "tool", binding.clone()),
            gateway_call_plan(2, "call_c", "tool", binding),
        ];
        let scheduler = GatewayScheduler {
            calls,
            omitted_items: Vec::new(),
            expanded_items: Vec::new(),
            policy: GatewaySchedulerPolicy::new(NonZeroUsize::new(2).expect("nonzero test limit")),
            timeout: Duration::ZERO,
            metrics: None,
        };

        let execution = tokio::spawn(async move {
            run_round(
                &scheduler,
                &ExecutorResponseBudget::with_limit(DEFAULT_MAX_RETAINED_RESPONSE_BYTES),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(1), blocked_started.notified())
            .await
            .expect("first call starts");
        tokio::time::timeout(Duration::from_secs(1), refilled_call_started.notified())
            .await
            .expect("third call refills the slot released by the completed second call");
        release_blocked.notify_one();

        let results = execution
            .await
            .expect("scheduler task joins")
            .expect("scheduler succeeds");
        assert_eq!(
            results.iter().map(|result| result.item_index).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[tokio::test]
    async fn mcp_list_tools_uses_shared_gateway_event_lifecycle() {
        let list_tools = McpListTools::new(
            "mcpl_1",
            "counter",
            vec![McpListTool::new(
                "increment",
                Some("Increment the counter".to_owned()),
                serde_json::json!({"type": "object", "properties": {}}),
                Some(serde_json::json!({"read_only": false})),
            )],
        );
        let discovered_output = OutputItem::McpListTools(list_tools.clone());
        let public_output =
            super::public_output_items(&[discovered_output], &ToolRegistry::default(), &[]).expect("public output");
        let plans = super::mcp_list_tools_event_plans(&public_output, 0);
        let (sender, mut receiver) = mpsc::channel(32);
        let mut relay = StreamRelay::client(sender, RelayLimits::default());
        for line in [
            r#"data: {"type":"response.created"}"#,
            r#"data: {"type":"response.in_progress"}"#,
        ] {
            let mut lifecycle = crate::events::normalize_sse_line(line).expect("lifecycle event");
            relay.emit_local(&mut lifecycle).await.expect("lifecycle event");
            receiver.try_recv().expect("lifecycle event is delivered");
        }

        super::emit_gateway_start_events(&plans, &mut relay)
            .await
            .expect("start events");
        super::emit_gateway_completed_events(&public_output, &plans, &mut relay)
            .await
            .expect("completed events");

        let events = iter::from_fn(|| receiver.try_recv().ok().map(StreamEvent::into_frame))
            .map(|event| parse_named_sse_event(&event.content))
            .collect::<Vec<_>>();
        assert_eq!(
            events
                .iter()
                .map(|event| event["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec![
                "response.output_item.added",
                "response.mcp_list_tools.in_progress",
                "response.mcp_list_tools.completed",
                "response.output_item.done",
            ]
        );
        assert_eq!(
            events
                .iter()
                .map(|event| event["sequence_number"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![2, 3, 4, 5]
        );
        assert_eq!(events[0]["item"]["tools"], serde_json::json!([]));
        assert_eq!(events[3]["item"]["tools"][0]["name"], "increment");
    }

    #[tokio::test]
    async fn compaction_uses_shared_gateway_event_lifecycle_without_intermediate_event() {
        let public_output = [OutputItem::Compaction(CompactionItem {
            agent: None,
            id: Some("cmp_1".to_owned()),
            encrypted_content: "durable summary".to_owned(),
        })];
        let plans = super::compaction_event_plans(&public_output, 0);
        let (sender, mut receiver) = mpsc::channel(32);
        let mut relay = StreamRelay::client(sender, RelayLimits::default());

        super::emit_gateway_start_events(&plans, &mut relay)
            .await
            .expect("start events");
        super::emit_gateway_completed_events(&public_output, &plans, &mut relay)
            .await
            .expect("completed events");

        let chunks = iter::from_fn(|| receiver.try_recv().ok().map(StreamEvent::into_frame))
            .map(|event| event.content)
            .collect::<Vec<_>>();
        let events = chunks
            .iter()
            .map(|chunk| parse_named_sse_event(chunk))
            .collect::<Vec<_>>();
        assert_eq!(
            events
                .iter()
                .map(|event| event["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["response.output_item.added", "response.output_item.done"]
        );
        assert_eq!(events[0]["item"], events[1]["item"]);
        assert_eq!(events[1]["item"]["encrypted_content"], "durable summary");

        let data_lines = chunks
            .iter()
            .filter_map(|chunk| chunk.lines().find(|line| line.starts_with("data: ")).map(str::to_owned));
        let response = ingest_lenient_to_eof(data_lines, "test-model").expect("valid SSE stream");
        assert_eq!(response.output.len(), 1);
        assert!(matches!(response.output[0], OutputItem::Compaction(_)));
    }

    #[tokio::test]
    async fn code_interpreter_gateway_events_follow_openai_lifecycle() {
        let plans = vec![super::GatewayEventPlan {
            follow_up_output: None,
            output_index: 4,
            started_output: Some(OutputItem::CodeInterpreterCall(CodeInterpreterCall {
                agent: None,
                id: "ci_1".to_owned(),
                container_id: "cntr_1".to_owned(),
                code: "print(6 * 7)".to_owned(),
                status: CodeInterpreterCallStatus::InProgress,
                outputs: None,
            })),
            completed_output: None,
            arguments: None,
        }];
        let final_item = OutputItem::CodeInterpreterCall(CodeInterpreterCall {
            agent: None,
            id: "ci_1".to_owned(),
            container_id: "cntr_1".to_owned(),
            code: "print(6 * 7)".to_owned(),
            status: CodeInterpreterCallStatus::Completed,
            outputs: Some(vec![CodeInterpreterCallOutput::logs("42\n".to_owned())]),
        });
        let (sender, mut receiver) = mpsc::channel(16);
        let mut relay = StreamRelay::client(sender, RelayLimits::default());

        super::emit_gateway_start_events(&plans, &mut relay)
            .await
            .expect("start events");
        super::emit_gateway_completed_events(slice::from_ref(&final_item), &plans, &mut relay)
            .await
            .expect("completed events");

        let events = iter::from_fn(|| receiver.try_recv().ok().map(StreamEvent::into_frame))
            .map(|event| parse_named_sse_event(&event.content))
            .collect::<Vec<_>>();
        assert_eq!(
            events
                .iter()
                .map(|event| event["type"].as_str().expect("event type"))
                .collect::<Vec<_>>(),
            vec![
                "response.output_item.added",
                "response.code_interpreter_call.in_progress",
                "response.code_interpreter_call_code.delta",
                "response.code_interpreter_call_code.done",
                "response.code_interpreter_call.interpreting",
                "response.code_interpreter_call.completed",
                "response.output_item.done",
            ]
        );
        assert_eq!(
            events
                .iter()
                .map(|event| event["sequence_number"].as_u64().expect("sequence number"))
                .collect::<Vec<_>>(),
            (0..7).collect::<Vec<_>>()
        );
        assert!(events.iter().all(|event| event["output_index"] == 4));
        assert_eq!(events[0]["item"]["id"], "ci_1");
        assert_eq!(events[0]["item"]["code"], "");
        assert!(events[0]["item"]["outputs"].is_null());
        assert_eq!(events[1]["item_id"], "ci_1");
        assert_eq!(events[2]["delta"], "print(6 * 7)");
        assert_eq!(events[3]["code"], "print(6 * 7)");
        assert_eq!(events[5]["item_id"], "ci_1");
        assert_eq!(events[6]["item"]["id"], "ci_1");
        assert_eq!(events[6]["item"]["code"], "print(6 * 7)");
        assert_eq!(events[6]["item"]["outputs"][0]["logs"], "42\n");

        // History keeps the public projection; the upstream projection lowers it to the model's function call.
        assert!(matches!(
            InOutItem::into_input_items(vec![InOutItem::Output(final_item)]).as_slice(),
            [InputItem::CodeInterpreterCall(call)] if call.id == "ci_1"
        ));
    }

    #[tokio::test]
    async fn mcp_gateway_events_follow_openai_lifecycle() {
        let call = FunctionToolCall {
            async_execution: false,
            agent: None,
            id: "fc_1".to_owned(),
            call_id: "call_1".to_owned(),
            name: "mcp__counter__increment".to_owned(),
            arguments: "{}".to_owned(),
            status: crate::types::event::MessageStatus::Completed,
            namespace: None,
        };
        let started = OutputItem::McpCall(crate::types::io::McpCall::new(
            "mcp_1",
            "counter",
            "increment",
            "",
            McpCallStatus::InProgress,
            None,
            None,
        ));
        let plans = vec![super::GatewayEventPlan {
            follow_up_output: None,
            output_index: 0,
            started_output: Some(started),
            completed_output: None,
            arguments: Some(call.arguments.clone()),
        }];
        let (sender, mut receiver) = mpsc::channel(32);
        let mut relay = StreamRelay::client(sender, RelayLimits::default());

        super::emit_gateway_start_events(&plans, &mut relay)
            .await
            .expect("start events");

        let mut start_events = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            let event = event.into_frame();
            start_events.push(parse_named_sse_event(&event.content));
        }
        assert_eq!(
            start_events
                .iter()
                .map(|event| event["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec![
                "response.output_item.added",
                "response.mcp_call.in_progress",
                "response.mcp_call_arguments.delta",
                "response.mcp_call_arguments.done"
            ]
        );
        assert_eq!(start_events[0]["item"]["type"], "mcp_call");
        assert_eq!(start_events[0]["item"]["arguments"], "");
        assert_eq!(start_events[2]["delta"], "{}");
        assert_eq!(start_events[3]["arguments"], "{}");
        assert_eq!(
            start_events
                .iter()
                .map(|event| event["sequence_number"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );

        let final_item = OutputItem::McpCall(crate::types::io::McpCall::new(
            "mcp_1",
            "counter",
            "increment",
            "{}",
            McpCallStatus::Completed,
            Some("1".to_owned()),
            None,
        ));
        let results = vec![GatewayCallResult {
            item_index: 0,
            input: vec![InputItem::FunctionCallOutput(ToolOutput::success("call_1", "1").into())],
            follow_up_output: None,
            public_output: Some(final_item),
            omitted: false,
        }];
        super::emit_gateway_completed_events(&results, &plans, &mut relay)
            .await
            .expect("completed events");

        let completed = receiver.try_recv().expect("mcp_call.completed").into_frame();
        let completed = parse_named_sse_event(&completed.content);
        assert_eq!(completed["type"], "response.mcp_call.completed");
        assert_eq!(completed["sequence_number"], 4);
        assert!(completed.get("item").is_none());

        let done = receiver.try_recv().expect("output_item.done").into_frame();
        let done = parse_named_sse_event(&done.content);
        assert_eq!(done["type"], "response.output_item.done");
        assert_eq!(done["sequence_number"], 5);
        assert_eq!(done["item"]["type"], "mcp_call");
        assert_eq!(done["item"]["output"], "1");
    }

    #[tokio::test]
    async fn failed_mcp_gateway_events_keep_contiguous_sequence_numbers() {
        let call = FunctionToolCall {
            async_execution: false,
            agent: None,
            id: "fc_1".to_owned(),
            call_id: "call_1".to_owned(),
            name: "mcp__counter__increment".to_owned(),
            arguments: "{}".to_owned(),
            status: crate::types::event::MessageStatus::Completed,
            namespace: None,
        };
        let plans = vec![super::GatewayEventPlan {
            follow_up_output: None,
            output_index: 0,
            started_output: Some(OutputItem::McpCall(crate::types::io::McpCall::new(
                "mcp_1",
                "counter",
                "increment",
                "",
                McpCallStatus::InProgress,
                None,
                None,
            ))),
            completed_output: None,
            arguments: Some(call.arguments.clone()),
        }];
        let results = vec![GatewayCallResult {
            item_index: 0,
            input: vec![InputItem::FunctionCallOutput(
                ToolOutput::failure("call_1", r#"{"error":"boom"}"#).into(),
            )],
            follow_up_output: None,
            public_output: Some(OutputItem::McpCall(crate::types::io::McpCall::new(
                "mcp_1",
                "counter",
                "increment",
                "{}",
                McpCallStatus::Failed,
                None,
                Some(crate::types::io::McpCallError::tool_execution("boom")),
            ))),
            omitted: false,
        }];
        let (sender, mut receiver) = mpsc::channel(32);
        let mut relay = StreamRelay::client(sender, RelayLimits::default());

        super::emit_gateway_start_events(&plans, &mut relay)
            .await
            .expect("start events");
        super::emit_gateway_completed_events(&results, &plans, &mut relay)
            .await
            .expect("failed events");

        let events = iter::from_fn(|| receiver.try_recv().ok().map(StreamEvent::into_frame))
            .map(|event| parse_named_sse_event(&event.content))
            .collect::<Vec<_>>();
        assert_eq!(
            events
                .iter()
                .map(|event| event["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec![
                "response.output_item.added",
                "response.mcp_call.in_progress",
                "response.mcp_call_arguments.delta",
                "response.mcp_call_arguments.done",
                "response.mcp_call.failed",
                "response.output_item.done",
            ]
        );
        assert_eq!(
            events
                .iter()
                .map(|event| event["sequence_number"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3, 4, 5]
        );
    }
}
