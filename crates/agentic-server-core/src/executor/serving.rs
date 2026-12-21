//! Lifecycle instrumentation at the executor boundary; no inference or cache I/O.

use chrono::Utc;

use crate::executor::request::{ExecutionContext, RequestContext};
use crate::types::io::{InOutItem, InputItem};
use crate::types::serving_policy::{ServingHintPolicy, ServingLifecycleEvent, ServingWaitKind};

impl RequestContext {
    pub(super) fn prepare_serving_lifecycle(&mut self, exec: &ExecutionContext) {
        let Some(policy) = exec
            .model_capabilities
            .for_model(&self.enriched_request.model)
            .and_then(|model| model.serving_hint_policy)
        else {
            self.serving_lifecycle = None;
            return;
        };
        if self.serving_lifecycle.is_some() {
            return;
        }
        self.serving_lifecycle = Some(
            self.checkpoint
                .as_ref()
                .filter(|parent| parent.metadata.model == self.enriched_request.model)
                .and_then(|parent| parent.metadata.serving_lifecycle.clone())
                .unwrap_or_default(),
        );
        if let Some(state) = &mut self.serving_lifecycle {
            if policy == ServingHintPolicy::HistoryOnly {
                state.tool_waits.get_or_insert_default();
            } else {
                state.tool_waits = None;
            }
        }
        let has_result = self.new_input_items.iter().any(|item| {
            matches!(
                item,
                InOutItem::Input(
                    InputItem::FunctionCallOutput(_)
                        | InputItem::CustomToolCallOutput(_)
                        | InputItem::ShellCallOutput(_)
                        | InputItem::ToolSearchOutput(_)
                )
            )
        });
        if has_result
            && self
                .serving_lifecycle
                .as_ref()
                .and_then(|state| state.wait)
                .is_some_and(|wait| wait.kind == ServingWaitKind::ClientTools)
        {
            self.observe_serving_lifecycle(ServingLifecycleEvent::ToolResultsReceived);
        }
    }

    pub(super) fn observe_serving_lifecycle(&mut self, event: ServingLifecycleEvent) {
        let Some(state) = &mut self.serving_lifecycle else {
            return;
        };
        let now = Utc::now().timestamp_millis();
        if event == ServingLifecycleEvent::ToolResultsReceived
            && let Some(wait) = state.wait
            && wait.kind == ServingWaitKind::ClientTools
            && let Some(waits) = &mut state.tool_waits
            && let Some(elapsed) = now.checked_sub(wait.started_ms).and_then(|v| u64::try_from(v).ok())
        {
            let mut results = self.new_input_items.iter().filter_map(|item| match item {
                InOutItem::Input(InputItem::FunctionCallOutput(output)) => Some(&output.call_id),
                _ => None,
            });
            if let Some(id) = results.next()
                && results.next().is_none()
            {
                waits.resolve(id, elapsed);
            }
        }
        state.observe(event, now);
        tracing::info!(target: "agentic_api::serving_hints", response_id = %self.response_id,
            event = ?event, wait_samples = state.tool_wait_samples,
            observed_wait_ms = state.observed_tool_wait_ms, "serving lifecycle");
    }
}
