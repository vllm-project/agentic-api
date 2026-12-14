//! Public computer-call lifecycle translation for client-executed canonical function calls.
//!
//! The reference stream for a `computer_call` has no argument deltas: `response.output_item.added` carries the call
//! without `actions`, and `response.output_item.done` carries the complete batch (recorded in
//! `tests/cassettes/computer`). The model's argument deltas are therefore buffered, not forwarded.

use std::collections::HashMap;

use super::{ToolEvent, ToolTranslator, ensure_function_call_size};
use crate::events::{EventFrame, SSEEventType};
use crate::executor::accumulator::AccumulatedFunctionCall;
use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::executor::gateway_accumulator::synthetic_event_at;
use crate::tool::{ComputerHandler, computer};
use crate::types::io::{ComputerCall, ComputerCallStatus, OutputItem};

#[derive(Debug, Default)]
pub(super) struct ComputerTranslator {
    /// Whether `response.output_item.added` was emitted for the started call.
    added: Option<bool>,
}

impl ToolTranslator for ComputerTranslator {
    fn translate(
        &mut self,
        event: ToolEvent<'_>,
        call: Option<AccumulatedFunctionCall<'_>>,
    ) -> ExecutorResult<Vec<EventFrame>> {
        if let ToolEvent::Added { .. } = event {
            self.added = Some(call.is_some());
            return Ok(call.map(|call| added_frame(&call)).transpose()?.into_iter().collect());
        }
        let added = self
            .added
            .as_mut()
            .ok_or_else(|| ExecutorError::StreamError("computer translator has no started call".to_owned()))?;
        let Some(call) = call else {
            return Ok(Vec::new());
        };
        ensure_function_call_size(call.arguments())?;
        let mut frames = Vec::new();
        if !matches!(event, ToolEvent::Delta(_)) && !*added {
            frames.push(added_frame(&call)?);
            *added = true;
        }
        if matches!(event, ToolEvent::Done(_)) {
            frames.push(done_frame(&call)?);
        }
        Ok(frames)
    }
}

fn added_frame(call: &AccumulatedFunctionCall<'_>) -> ExecutorResult<EventFrame> {
    let item = OutputItem::ComputerCall(ComputerCall {
        agent: call.item.agent.clone(),
        id: Some(computer::public_item_id(&call.item.id)),
        call_id: call.item.call_id.clone(),
        actions: None,
        pending_safety_checks: None,
        status: Some(ComputerCallStatus::InProgress),
        extra: HashMap::new(),
    });
    let item = serde_json::to_value(item).map_err(ExecutorError::JsonError)?;
    synthetic_event_at(
        SSEEventType::OutputItemAdded,
        u64::from(call.output_index),
        [("item".to_owned(), item)],
    )
}

fn done_frame(call: &AccumulatedFunctionCall<'_>) -> ExecutorResult<EventFrame> {
    let item = ComputerHandler::output_item(call.item).ok_or_else(|| {
        ExecutorError::StreamError("computer function call contains invalid action arguments".to_owned())
    })?;
    let item = serde_json::to_value(item).map_err(ExecutorError::JsonError)?;
    synthetic_event_at(
        SSEEventType::OutputItemDone,
        u64::from(call.output_index),
        [("item".to_owned(), item)],
    )
}
