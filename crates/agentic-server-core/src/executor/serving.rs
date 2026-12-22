//! Lifecycle instrumentation at the executor boundary; no inference or cache I/O.

use chrono::Utc;

use crate::executor::request::{ExecutionContext, RequestContext};
use crate::tool::ToolRegistry;
use crate::types::io::{InOutItem, InputItem, OutputItem};
use crate::types::request_response::ServingHintsBackend;
use crate::types::serving_policy::{ServingLifecycleEvent, ServingWaitKind};

impl RequestContext {
    pub(super) fn prepare_serving_lifecycle(&mut self, exec: &ExecutionContext) {
        let Some(model) = exec
            .model_capabilities
            .for_model(&self.enriched_request.model)
            .filter(|model| model.serving_hint_policy.is_some())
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
            if model.serving_hints_backend == Some(ServingHintsBackend::Dynamo)
                || (model.serving_hints_backend == Some(ServingHintsBackend::VllmKvHints)
                    && exec.direct_inference.is_some())
            {
                state.tool_waits.get_or_insert_default();
            } else {
                state.tool_waits = None;
            }
        }
        if self
            .serving_lifecycle
            .as_ref()
            .and_then(|state| state.wait)
            .is_some_and(|wait| wait.kind == ServingWaitKind::ClientTools)
            && self.new_input_items.iter().any(is_client_result)
        {
            self.observe_serving_lifecycle(ServingLifecycleEvent::ToolResultsReceived);
        }
    }

    /// Only a single blocking client function can own the observed wait.
    pub(super) fn track_client_tool(&mut self, output: &[OutputItem], registry: &ToolRegistry) {
        let Some(waits) = self
            .serving_lifecycle
            .as_mut()
            .and_then(|state| state.tool_waits.as_mut())
        else {
            return;
        };
        let mut calls = output.iter().filter(|item| registry.requires_client_action(item));
        if let Some(OutputItem::FunctionCall(call)) = calls.next()
            && !call.async_execution
            && calls.next().is_none()
        {
            waits.dispatch(&call.name, &call.call_id);
        } else {
            waits.cancel();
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
            let mut results = self.new_input_items.iter().filter(|item| is_client_result(item));
            if let Some(InOutItem::Input(InputItem::FunctionCallOutput(output))) = results.next()
                && results.next().is_none()
            {
                waits.resolve(&output.call_id, elapsed);
            }
        }
        state.observe(event, now);
        tracing::info!(target: "agentic_api::serving_hints", response_id = %self.response_id,
            event = ?event, wait_samples = state.tool_wait_samples,
            observed_wait_ms = state.observed_tool_wait_ms, "serving lifecycle");
    }
}

fn is_client_result(item: &InOutItem) -> bool {
    matches!(
        item,
        InOutItem::Input(
            InputItem::FunctionCallOutput(_)
                | InputItem::CustomToolCallOutput(_)
                | InputItem::ShellCallOutput(_)
                | InputItem::ComputerCallOutput(_)
                | InputItem::ToolSearchOutput(_)
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::request_response::RequestPayload;
    use crate::types::serving_policy::{ServingLifecycleState, ToolWaits};
    use serde_json::json;

    #[test]
    fn per_tool_history_accepts_only_one_matching_function_result() {
        for (ids, expected) in [(vec!["pending"], 1), (vec!["wrong"], 0), (vec!["pending", "other"], 0)] {
            let request: RequestPayload = serde_json::from_value(json!({"model":"test","input":"test"})).unwrap();
            let mut ctx = RequestContext::fresh(request.clone(), request, "resp_test".into());
            let mut waits = ToolWaits::default();
            waits.dispatch("read", "pending");
            let mut state = ServingLifecycleState {
                tool_waits: Some(waits),
                ..Default::default()
            };
            state.observe(
                ServingLifecycleEvent::ClientToolsDispatched,
                Utc::now().timestamp_millis() - 2_000,
            );
            ctx.serving_lifecycle = Some(state);
            for id in ids {
                let result = serde_json::from_value(json!({
                    "type": "function_call_output", "call_id": id, "output": "ok"
                }))
                .unwrap();
                ctx.new_input_items.push(InOutItem::Input(result));
            }
            ctx.observe_serving_lifecycle(ServingLifecycleEvent::ToolResultsReceived);
            let state = ctx.serving_lifecycle.unwrap();
            assert!(state.wait.is_none());
            assert_eq!(state.tool_retention().timing("read").samples, expected);
        }
    }
}
