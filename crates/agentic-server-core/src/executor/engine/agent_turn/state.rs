//! What a turn keeps while it is paused, and how it goes on from there.

use std::num::NonZeroUsize;

use super::output_allowance::OutputAllowance;
use super::round_policy::AsyncContinuations;
use super::{AgentTurn, build_tool_registry};
use crate::executor::error::ExecutorResult;
use crate::executor::gateway::BuiltInToolCallBudget;
use crate::executor::pipeline::AgentPipeline;
use crate::executor::request::ExecutionContext;
use crate::executor::response_budget::ExecutorResponseBudget;
use crate::tool::ToolRegistry;
use crate::types::io::{OutputItem, ResponsesInput};

/// A resumable execution snapshot. Canonical input remains with the coordinator
/// while an owned copy of this state is used by cancellable round work.
#[derive(Clone)]
pub(in crate::executor::engine) struct AgentExecutionState {
    registry: ToolRegistry,
    max_rounds: NonZeroUsize,
    next_round: usize,
    tool_call_budget: BuiltInToolCallBudget,
    output_allowance: OutputAllowance,
    async_continuations: AsyncContinuations,
}

impl AgentExecutionState {
    /// Rebuild the registry after live discovery without restarting the round budget.
    pub(in crate::executor::engine) async fn refresh_tools(
        &mut self,
        agent: &mut AgentPipeline,
        exec: &ExecutionContext,
        budget: &ExecutorResponseBudget,
    ) -> ExecutorResult<()> {
        self.registry = build_tool_registry(agent, exec, budget, None).await?;
        Ok(())
    }

    pub(in crate::executor::engine) fn take_discovery_output(&mut self, history: &ResponsesInput) -> Vec<OutputItem> {
        // Discovery belongs to the response, including agents whose forked
        // context omits the root's already-published discovery item.
        self.registry.cache_listed_mcp_tools(history);
        let output = self
            .registry
            .mcp_list_tool_items()
            .cloned()
            .map(OutputItem::McpListTools)
            .collect();
        self.registry.clear_mcp_list_tool_items();
        output
    }
    pub(in crate::executor::engine) fn requires_client_action(&self, item: &OutputItem) -> bool {
        self.registry.requires_client_action(item)
    }
    pub(in crate::executor::engine) fn restart(&mut self) {
        self.next_round = 0;
        self.async_continuations = AsyncContinuations::default();
    }
}

impl<'a> AgentTurn<'a> {
    pub(in crate::executor::engine) fn resume(
        pipeline: &'a mut AgentPipeline,
        exec_ctx: &'a ExecutionContext,
        state: AgentExecutionState,
    ) -> Self {
        Self {
            pipeline,
            exec_ctx,
            registry: state.registry,
            max_rounds: state.max_rounds,
            next_round: state.next_round,
            tool_call_budget: state.tool_call_budget,
            output_allowance: state.output_allowance,
            async_continuations: state.async_continuations,
        }
    }

    pub(in crate::executor::engine) fn execution_state(&self) -> AgentExecutionState {
        AgentExecutionState {
            registry: self.registry.clone(),
            max_rounds: self.max_rounds,
            next_round: self.next_round,
            tool_call_budget: self.tool_call_budget.clone(),
            output_allowance: self.output_allowance,
            async_continuations: self.async_continuations,
        }
    }
}
