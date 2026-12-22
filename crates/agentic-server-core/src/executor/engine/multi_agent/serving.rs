//! Serving observations follow the coordinator's existing ownership decisions.
use super::{MultiAgentRun, now_ms};
use crate::types::agent::AgentTurnKey;
use crate::types::serving_policy::ServingLifecycleEvent;

impl MultiAgentRun {
    pub(super) fn observe_serving(&mut self, turn: &AgentTurnKey, event: ServingLifecycleEvent) {
        let Some(state) = self
            .contexts
            .get_mut(&turn.agent)
            .and_then(|context| context.stored.serving_lifecycle.as_mut())
        else {
            return;
        };
        state.observe(event, now_ms());
        tracing::info!(target: "agentic_api::serving_hints", response_id = %self.payload.id,
            agent = %turn.agent, event = ?event, wait_samples = state.tool_wait_samples,
            observed_wait_ms = state.observed_tool_wait_ms, "serving lifecycle");
    }
}
