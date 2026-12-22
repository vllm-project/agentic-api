//! Explicit root compaction uses the same safe-prefix plan as automatic compaction.
use super::{MultiAgentRun, invalid, now_ms, registry_error, restore_agents};
use crate::executor::{
    error::ExecutorResult,
    multi_agent::{CheckpointLimits, CompactionPlan, ValidatedTreeCheckpoint, collaboration::attribution},
    pipeline::AgentPipeline,
    request::ExecutionContext,
    response_budget::ExecutorResponseBudget,
    telemetry::stages::CompactionTrigger,
};
use crate::types::{
    agent_tree::StoredTreeSnapshot,
    io::{CompactionItem, InOutItem, InputItem, ResponseUsage},
    serving_policy::ServingLifecycleEvent,
};
impl MultiAgentRun {
    // No agent tasks are running during this operation: the restored snapshot is
    // exclusively owned until the caller persists the resulting response and tree.
    pub(crate) async fn compact_root(
        pipeline: &mut AgentPipeline,
        exec: &ExecutionContext,
    ) -> ExecutorResult<(CompactionItem, ResponseUsage, Option<String>)> {
        let auth = pipeline.upstream_headers().cloned();
        let ctx = &mut pipeline.request;
        let budget = ExecutorResponseBudget::with_limit(exec.responses_config.max_retained_bytes);
        let mut restored = restore_agents(ctx, exec, &budget)?;
        ctx.new_input_items
            .retain(|item| !matches!(item, InOutItem::Input(InputItem::CompactionTrigger)));
        if restored.continuing_tree && !ctx.new_input_items.is_empty() {
            restored.continue_input(&ctx.response_id, &ctx.new_input_items)?;
        }
        let root = restored
            .agents
            .iter_mut()
            .find(|agent| agent.identity.is_root())
            .expect("validated tree has a root");
        root.history.retain(|item| !item.is_compaction_trigger());
        let plan = CompactionPlan::resolved_prefix(
            &root.identity,
            0,
            &root.history,
            &ctx.enriched_request,
            CompactionTrigger::InputItem,
        )?
        .ok_or_else(|| invalid("no resolved root context available for compaction"))?;
        let mut result = plan.execute(exec, auth).await?;
        let usage = result.usage();
        let service_tier = result.window.service_tier.take();
        result.window.compaction.agent = Some(attribution(&root.identity));
        let compaction = result
            .commit(0, &mut root.history)
            .ok_or_else(|| invalid("root context changed during explicit compaction"))?;
        if let Some(state) = &mut root.serving_lifecycle {
            state.observe(ServingLifecycleEvent::ContextReplaced, now_ms());
        }
        for agent in &mut restored.agents {
            restored.registry.checkpoint_agent(agent).map_err(registry_error)?;
        }
        let config = ctx
            .enriched_request
            .multi_agent
            .clone()
            .expect("multi-agent request validated");
        ctx.multi_agent_tree = Some(ValidatedTreeCheckpoint::from_stored(
            StoredTreeSnapshot {
                version: 1,
                config,
                agents: restored.agents,
                client_calls: restored.pending.checkpoint(),
            },
            &CheckpointLimits::for_response(exec.responses_config.max_retained_bytes),
        )?);
        Ok((compaction, usage, service_tier))
    }
}
