//! Lifecycle instrumentation at the executor boundary; no inference or cache I/O.

use chrono::Utc;

use crate::executor::request::{ExecutionContext, RequestContext};
use crate::types::io::{InOutItem, InputItem};
use crate::types::serving_policy::{ServingLifecycleEvent, ServingWaitKind};

impl RequestContext {
    pub(super) fn prepare_serving_lifecycle(&mut self, exec: &ExecutionContext) {
        if exec
            .model_capabilities
            .for_model(&self.enriched_request.model)
            .and_then(|model| model.serving_hint_policy)
            .is_none()
        {
            self.serving_lifecycle = None;
            return;
        }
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
        state.observe(event, Utc::now().timestamp_millis());
        tracing::info!(target: "agentic_api::serving_hints", response_id = %self.response_id,
            event = ?event, wait_samples = state.tool_wait_samples,
            observed_wait_ms = state.observed_tool_wait_ms, "serving lifecycle");
    }
}
