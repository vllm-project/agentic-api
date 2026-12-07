//! Response accumulation and parsing utilities.
//!
//! Handles both streaming (SSE) and non-streaming JSON response formats,
//! accumulating semantic events into a unified `ResponsePayload` structure.
//!
//! The executor processes SSE lines inline through `AgentPipeline` and its
//! round-scoped ingestion state; `decode_upstream` runs the same round for a
//! complete upstream body.

use std::collections::HashMap;

use crate::events::{
    ClassifiedSseLine, EventFrame, EventPayload, SSEEventType, SSEItemType, ValidatedFrame, normalize_sse_data_checked,
    validate_frame,
};
use crate::executor::error::ExecutorResult;
use crate::executor::response_budget::{ExecutorResponseBudget, RETAINED_CONTAINER_OVERHEAD_BYTES, RetainedAccount};
use crate::types::event::ResponseStatus;
use crate::types::io::{FunctionToolCall, OutputItem, ResponseUsage};
use crate::types::request_response::{IncompleteDetails, ResponseSampling};

mod active;
mod active_text;
mod identity;
use identity::{
    CallIdObservation, invalid_lifecycle, invalid_lifecycle_or_id, invalid_stream, item_identity, output_item_call_id,
};
mod completion;
mod details;
mod json;
mod slot;
mod terminal;

use active::ActiveItem;
use slot::{OutputIndex, SlotMap, SlotState};

/// Validation policy selected once for an accumulator's lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Validation {
    Strict,
    Lenient,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum StreamLifecycle {
    #[default]
    AwaitingCreated,
    Created,
    InProgress,
    Terminal,
}

enum EventDisposition {
    Emit(Option<OutputIndex>),
    Ignore,
}

impl EventDisposition {
    fn item(index: Option<OutputIndex>) -> Self {
        match index {
            Some(index) => Self::Emit(Some(index)),
            None => Self::Ignore,
        }
    }

    fn into_frame(self, mut frame: EventFrame) -> Option<EventFrame> {
        match self {
            Self::Emit(index) => {
                if let Some(index) = index {
                    frame.set_output_index(index.get());
                }
                Some(frame)
            }
            Self::Ignore => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct AccumulatedFunctionCall<'a> {
    pub(super) item: &'a FunctionToolCall,
    pub(super) output_index: u32,
    arguments: &'a str,
}

impl AccumulatedFunctionCall<'_> {
    pub(super) fn arguments(&self) -> &str {
        if self.item.arguments.is_empty() {
            self.arguments
        } else {
            &self.item.arguments
        }
    }
}

/// Accumulates LLM response chunks from streaming or non-streaming sources.
#[derive(Debug)]
pub struct ResponseAccumulator {
    validation: Validation,
    response_id: String,
    output: Vec<OutputItem>,
    usage: Option<ResponseUsage>,
    service_tier: Option<String>,
    service_tier_account: RetainedAccount,
    /// The latest values the upstream reported.
    sampling: ResponseSampling,
    status: ResponseStatus,
    incomplete_details: Option<IncompleteDetails>,
    error: Option<serde_json::Value>,
    terminal_details_account: RetainedAccount,
    /// Per-round active and completed items, keyed by validated output index.
    slots: SlotMap,
    strict_call_ids: HashMap<u32, CallIdObservation>,
    stream_lifecycle: StreamLifecycle,
    pub(super) budget: Option<ExecutorResponseBudget>,
}

impl ResponseAccumulator {
    /// An accumulator with no identity: the upstream response supplies its ID, and the request
    /// context stamps the public identity afterwards (`RequestContext::inject_ids`).
    pub(super) fn with_validation(validation: Validation) -> Self {
        Self {
            validation,
            response_id: String::new(),
            output: Vec::new(),
            usage: None,
            service_tier: None,
            service_tier_account: RetainedAccount::default(),
            sampling: ResponseSampling::default(),
            status: ResponseStatus::InProgress,
            incomplete_details: None,
            error: None,
            terminal_details_account: RetainedAccount::default(),
            slots: SlotMap::default(),
            strict_call_ids: HashMap::new(),
            stream_lifecycle: StreamLifecycle::AwaitingCreated,
            budget: None,
        }
    }

    /// An executor round's accumulator, with the response's retained-size budget.
    pub(super) fn with_validation_and_budget(validation: Validation, budget: Option<ExecutorResponseBudget>) -> Self {
        let mut acc = Self::with_validation(validation);
        acc.budget = budget;
        acc
    }

    /// Normalize classified data once, then validate and fold under the fixed policy.
    #[cfg(test)]
    pub(super) fn process_line(&mut self, line: ClassifiedSseLine) -> ExecutorResult<Option<EventFrame>> {
        let Some(frame) = self.normalize_line(line)? else {
            return Ok(None);
        };
        self.process_event_frame(frame)
    }

    /// Whether this round has already settled on its first terminal event and
    /// can discard everything that follows.
    fn absorbs_post_terminal_input(&self) -> bool {
        self.validation == Validation::Lenient && self.stream_lifecycle == StreamLifecycle::Terminal
    }

    pub(super) fn normalize_line(&self, line: ClassifiedSseLine) -> ExecutorResult<Option<EventFrame>> {
        let ClassifiedSseLine::Data(data) = line else {
            return Ok(None);
        };
        let frame = match normalize_sse_data_checked(&data) {
            Ok(frame) => frame,
            Err(error) => {
                // A lenient round keeps its first terminal outcome even when a
                // late frame cannot be normalized, such as an invalid
                // `output_index`. Strict rounds still reject the frame.
                if self.absorbs_post_terminal_input() {
                    return Ok(None);
                }
                return Err(invalid_stream(error.to_string()));
            }
        };
        let Some(frame) = frame else {
            if self.validation == Validation::Strict {
                return Err(invalid_stream("upstream stream contains a malformed data frame"));
            }
            return Ok(None);
        };
        Ok(Some(frame))
    }

    /// Shares validation and assembly between normalized frames and HTTP/SSE input.
    pub(super) fn process_event_frame(&mut self, frame: EventFrame) -> ExecutorResult<Option<EventFrame>> {
        let disposition = self.process_normalized_event(&frame)?;
        let Some(mut frame) = disposition.into_frame(frame) else {
            return Ok(None);
        };
        if let EventPayload::OutputItemDone {
            item_id,
            item_type: SSEItemType::CodeInterpreterCall,
            output_index: Some(index),
            ..
        } = &frame.payload
            && item_id.is_empty()
            && let Some(OutputItem::CodeInterpreterCall(call)) = self
                .slots
                .get(OutputIndex::new(*index))
                .and_then(|slot| slot.state.done_item())
        {
            frame.set_done_item_id(&call.id);
        }
        Ok(Some(frame))
    }

    fn process_normalized_event(&mut self, frame: &EventFrame) -> ExecutorResult<EventDisposition> {
        if self.stream_lifecycle == StreamLifecycle::Terminal {
            if self.validation == Validation::Strict {
                return Err(invalid_stream(
                    "upstream stream contains an event after its terminal event",
                ));
            }
            let repeated_terminal = match (&frame.payload, frame.event_type) {
                (EventPayload::Response { id, .. }, SSEEventType::ResponseCompleted) => {
                    self.status == ResponseStatus::Completed && self.same_response(id)
                }
                (EventPayload::Response { id, .. }, SSEEventType::ResponseFailed) => {
                    self.status == ResponseStatus::Error && self.same_response(id)
                }
                (EventPayload::Response { id, .. }, SSEEventType::ResponseIncomplete) => {
                    self.status == ResponseStatus::Incomplete && self.same_response(id)
                }
                _ => false,
            };
            if !repeated_terminal {
                return Ok(EventDisposition::Ignore);
            }
        }
        let validated = match self.validation {
            Validation::Strict => {
                let validated = validate_frame(frame).map_err(|error| invalid_stream(error.to_string()))?;
                self.validate_strict_transition(frame)?;
                Some(validated)
            }
            Validation::Lenient => None,
        };
        // Every lifecycle event reports these, so a stream cut before its terminal event keeps them.
        if let EventPayload::Response { sampling, .. } = &frame.payload {
            self.sampling = sampling.or(self.sampling);
        }
        self.capture_terminal_details_if_needed(frame)?;
        self.process_event_checked(frame, validated.as_ref())
    }

    /// Whether a terminal event belongs to the response this stream captured.
    /// An empty captured or event id cannot be compared, so it is accepted; a
    /// different non-empty id is a second response leaking into the stream, and
    /// its terminal is absorbed instead of overwriting the first one.
    fn same_response(&self, id: &str) -> bool {
        self.response_id.is_empty() || id.is_empty() || id == self.response_id.as_str()
    }

    fn validate_strict_transition(&mut self, frame: &EventFrame) -> ExecutorResult<()> {
        let event_name = frame.wire.event_type.as_deref().unwrap_or("streaming event");
        match (&frame.event_type, &frame.payload) {
            (SSEEventType::ResponseCreated, EventPayload::Response { .. }) => {
                if self.stream_lifecycle != StreamLifecycle::AwaitingCreated {
                    return Err(invalid_lifecycle(event_name));
                }
            }
            (SSEEventType::ResponseInProgress, EventPayload::Response { id, .. }) => {
                if self.stream_lifecycle != StreamLifecycle::Created || id != &self.response_id {
                    return Err(invalid_lifecycle_or_id(event_name));
                }
            }
            (
                SSEEventType::ResponseCompleted | SSEEventType::ResponseFailed | SSEEventType::ResponseIncomplete,
                EventPayload::Response { id, .. },
            ) => {
                if self.stream_lifecycle != StreamLifecycle::InProgress || id != &self.response_id {
                    return Err(invalid_lifecycle_or_id(event_name));
                }
                if self.slots.has_active() {
                    return Err(invalid_stream("upstream stream ended with unfinished output items"));
                }
                self.validate_terminal_output(frame, frame.event_type != SSEEventType::ResponseFailed)?;
            }
            _ => self.require_in_progress(event_name)?,
        }
        Ok(())
    }

    fn require_in_progress(&self, event_name: &str) -> ExecutorResult<()> {
        if self.stream_lifecycle == StreamLifecycle::InProgress {
            return Ok(());
        }
        Err(invalid_lifecycle(event_name))
    }

    fn observe_strict_call_id(&mut self, output_index: u32, call_id: Option<&str>) {
        self.strict_call_ids.entry(output_index).or_default().observe(call_id);
    }

    pub(super) fn accumulated_item_type(&self, output_index: u32) -> Option<SSEItemType> {
        self.slots.get(OutputIndex::new(output_index))?.state.item_type()
    }

    pub(super) fn accumulated_function_call(&self, output_index: u32) -> Option<AccumulatedFunctionCall<'_>> {
        let slot = self.slots.get(OutputIndex::new(output_index))?;
        match &slot.state {
            SlotState::Active(ActiveItem::FunctionCall(state)) => Some(AccumulatedFunctionCall {
                item: &state.item,
                output_index,
                arguments: &state.arguments,
            }),
            SlotState::Done(OutputItem::FunctionCall(item)) => Some(AccumulatedFunctionCall {
                item,
                output_index,
                arguments: &item.arguments,
            }),
            _ => None,
        }
    }

    /// Feeds typed test fixtures through the same policy-controlled transitions as ingestion.
    #[cfg(test)]
    fn process_event(&mut self, frame: &EventFrame) {
        let _ = self.process_normalized_event(frame);
    }

    fn process_event_checked(
        &mut self,
        frame: &EventFrame,
        validated: Option<&ValidatedFrame<'_>>,
    ) -> ExecutorResult<EventDisposition> {
        match (&frame.event_type, &frame.payload) {
            (SSEEventType::ResponseCreated, EventPayload::Response { id, .. }) if !id.is_empty() => {
                if let Some(budget) = &self.budget {
                    budget.consume(RETAINED_CONTAINER_OVERHEAD_BYTES + id.len())?;
                }
                self.response_id.clone_from(id);
                self.stream_lifecycle = StreamLifecycle::Created;
            }
            (SSEEventType::ResponseInProgress, EventPayload::Response { .. }) => {
                self.stream_lifecycle = StreamLifecycle::InProgress;
            }
            (
                event_type @ (SSEEventType::ResponseCompleted
                | SSEEventType::ResponseFailed
                | SSEEventType::ResponseIncomplete),
                EventPayload::Response {
                    usage, service_tier, ..
                },
            ) => self.finish_response_event(*event_type, *usage, service_tier.clone())?,
            _ => {
                let Some(identity) = item_identity(frame, validated) else {
                    return Ok(EventDisposition::Emit(None));
                };
                let index = match frame.event_type {
                    SSEEventType::OutputItemAdded => {
                        self.slots
                            .open(identity, &frame.payload, self.validation, self.budget.as_ref())?
                    }
                    SSEEventType::OutputItemDone => self.slots.complete(
                        identity,
                        &frame.payload,
                        validated
                            .and_then(|frame| frame.item.as_ref())
                            .and_then(|item| item.done_item.as_ref()),
                        self.validation,
                        self.budget.as_ref(),
                    )?,
                    _ => self
                        .slots
                        .apply(identity, &frame.payload, self.validation, self.budget.as_ref())?,
                };
                if self.validation == Validation::Strict
                    && let Some(index) = index
                {
                    match &frame.payload {
                        EventPayload::OutputItemAdded { call_id, .. }
                        | EventPayload::FunctionCallArgsDelta { call_id, .. }
                        | EventPayload::FunctionCallArgsDone { call_id, .. } => {
                            self.observe_strict_call_id(index.get(), call_id.as_deref());
                        }
                        EventPayload::OutputItemDone { .. } => {
                            let call_id = self
                                .slots
                                .get(index)
                                .and_then(|slot| slot.state.done_item())
                                .and_then(output_item_call_id);
                            self.strict_call_ids.entry(index.get()).or_default().observe(call_id);
                        }
                        _ => {}
                    }
                }
                return Ok(EventDisposition::item(index));
            }
        }
        Ok(EventDisposition::Emit(None))
    }
}

#[cfg(test)]
mod budget_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod identity_tests;

#[cfg(test)]
mod policy_tests;
