//! Retained response metadata, independent of output-item assembly.

use super::ResponseAccumulator;
use crate::events::{EventFrame, EventPayload, SSEEventType};
use crate::executor::error::ExecutorResult;
use crate::executor::response_budget::RetainedSize;
use crate::types::request_response::{IncompleteDetails, ResponseSampling};
use crate::utils::common::deserialize_from_value_opt;
use serde_json::Value;

impl ResponseAccumulator {
    pub(super) fn capture_response_details(&mut self, frame: &EventFrame) -> ExecutorResult<()> {
        if !matches!(frame.payload, EventPayload::Response { .. }) {
            return Ok(());
        }
        let Some(response) = frame.wire.rest.get("response").and_then(Value::as_object) else {
            return Ok(());
        };
        // Every lifecycle event reports these, so a stream cut before its terminal event keeps them.
        self.sampling = ResponseSampling::reported(response).or(self.sampling);
        if !matches!(
            frame.event_type,
            SSEEventType::ResponseCompleted | SSEEventType::ResponseFailed | SSEEventType::ResponseIncomplete
        ) {
            return Ok(());
        }
        let incomplete_details = response
            .get("incomplete_details")
            .cloned()
            .and_then(deserialize_from_value_opt::<IncompleteDetails>);
        let error = response.get("error").filter(|error| !error.is_null());
        self.terminal_details_account.reconcile(
            self.budget.as_ref(),
            incomplete_details.retained_bytes() + error.map_or(0, RetainedSize::retained_bytes),
        )?;
        self.incomplete_details = incomplete_details;
        self.error = error.cloned();
        Ok(())
    }
}
