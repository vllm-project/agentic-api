//! Sessions wire presentation at the existing ordered relay boundary.
//! Item assembly, tool translation, and completion remain in shared ingestion.

use super::projection::{AgentRoundId, SourceProjection};
use super::{RelaySink, StreamRelay};
use crate::events::{EventFrame, EventPayload, SSEEventType};
use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::executor::response_events::session::SessionChannel;
use crate::types::agent::AgentIdentity;
use crate::types::agent_sessions::{SessionEventData, SessionItem, SessionTurnIdentity};
use crate::types::event::MessageStatus;
use crate::types::io::{FunctionToolCall, FunctionToolResultMessage, InputItem};
use crate::types::io::{InOutItem, InputContent};
use crate::types::io::{OutputItem, ReasoningSummaryContent};
use crate::utils::common::deserialize_from_value;
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;

pub(super) struct SessionPresentation {
    channel: Arc<SessionChannel>,
    identity: SessionTurnIdentity,
    addresses: SourceProjection,
}

impl SessionPresentation {
    pub(super) fn new(identity: SessionTurnIdentity, channel: Arc<SessionChannel>, output_offset: usize) -> Self {
        Self {
            channel,
            identity,
            addresses: SourceProjection::with_start(output_offset),
        }
    }

    pub(super) fn present(&mut self, frame: &EventFrame) -> ExecutorResult<()> {
        emit(frame, &self.channel, &self.identity, &mut self.addresses)
    }
}

fn emit(
    frame: &EventFrame,
    channel: &SessionChannel,
    identity: &SessionTurnIdentity,
    addresses: &mut SourceProjection,
) -> ExecutorResult<()> {
    let normalized;
    let frame = if matches!(frame.payload, EventPayload::None)
        && matches!(
            frame.event_type,
            SSEEventType::OutputTextDelta
                | SSEEventType::OutputTextDone
                | SSEEventType::ReasoningSummaryTextDelta
                | SSEEventType::ReasoningSummaryTextDone
        ) {
        normalized = EventFrame::try_from(frame.wire.clone())?;
        &normalized
    } else {
        frame
    };
    let source = AgentRoundId {
        agent: AgentIdentity::root(),
        round: 0,
    };
    let Some(local) = frame.wire.output_index else {
        return Ok(());
    };
    if matches!(
        frame.event_type,
        SSEEventType::OutputItemAdded | SSEEventType::OutputItemDone
    ) {
        return emit_item(frame, channel, identity, addresses, &source, local);
    }
    // Only events for a public item receive a session address. Hidden discovery and raw reasoning stay internal.
    if !matches!(
        frame.event_type,
        SSEEventType::OutputTextDelta
            | SSEEventType::OutputTextDone
            | SSEEventType::ContentPartAdded
            | SSEEventType::ContentPartDone
            | SSEEventType::ReasoningSummaryTextDelta
            | SSEEventType::ReasoningSummaryTextDone
            | SSEEventType::ReasoningSummaryPartAdded
            | SSEEventType::ReasoningSummaryPartDone
    ) {
        return Ok(());
    }
    let output_index = checked_index(addresses.index(&source, local)?)?;
    let event = text_event(frame, identity, output_index)
        .map_or_else(|| part_event(frame, identity, output_index), |event| Ok(Some(event)))?;
    if let Some(event) = event {
        channel.emit(event)?;
    }
    Ok(())
}

fn emit_item(
    frame: &EventFrame,
    channel: &SessionChannel,
    identity: &SessionTurnIdentity,
    addresses: &mut SourceProjection,
    source: &AgentRoundId,
    local: u64,
) -> ExecutorResult<()> {
    let output: OutputItem = match &frame.payload {
        EventPayload::OutputItemAdded {
            initial_item: Some(item),
            ..
        } => *item.clone(),
        _ => deserialize_from_value(frame.wire.rest.get("item").cloned().ok_or_else(missing_item)?)?,
    };
    let id = output.id().ok_or_else(missing_item)?.to_owned();
    let function = matches!(output, OutputItem::FunctionCall(_));
    if function && frame.event_type == SSEEventType::OutputItemAdded {
        return Ok(());
    }
    let Some(mut item) = SessionItem::from_output(output, &identity.turn_id)
        .map_err(|error| ExecutorError::StreamError(error.to_string()))?
    else {
        return Ok(());
    };
    let added = frame.event_type == SSEEventType::OutputItemAdded || function;
    let index = if added {
        addresses.added(source, local, &id)?
    } else {
        addresses.index(source, local)?
    };
    let output_index = Some(checked_index(index)?);
    if function && let InOutItem::Output(OutputItem::FunctionCall(call)) = &mut item.data {
        call.status = MessageStatus::InProgress;
    }
    let event = if added {
        SessionEventData::ItemAdded {
            session_id: identity.session_id.clone(),
            turn_id: identity.turn_id.clone(),
            output_index,
            item,
        }
    } else {
        SessionEventData::ItemDone {
            session_id: identity.session_id.clone(),
            turn_id: identity.turn_id.clone(),
            output_index,
            item,
        }
    };
    channel.emit(event)
}

fn text_event(frame: &EventFrame, identity: &SessionTurnIdentity, output_index: u32) -> Option<SessionEventData> {
    let session_id = identity.session_id.clone();
    let turn_id = identity.turn_id.clone();
    let event = match &frame.payload {
        EventPayload::TextDelta {
            delta,
            item_id,
            content_index,
            ..
        } => SessionEventData::TextDelta {
            session_id,
            turn_id,
            output_index,
            item_id: item_id.clone(),
            content_index: *content_index,
            delta: delta.clone(),
        },
        EventPayload::TextDone {
            text,
            item_id,
            content_index,
            ..
        } => SessionEventData::TextDone {
            session_id,
            turn_id,
            output_index,
            item_id: item_id.clone(),
            content_index: *content_index,
            text: text.clone(),
        },
        EventPayload::ReasoningSummaryTextDelta {
            item_id,
            summary_index,
            delta,
            ..
        } => SessionEventData::SummaryDelta {
            session_id,
            turn_id,
            output_index,
            item_id: item_id.clone(),
            summary_index: *summary_index,
            delta: delta.clone(),
        },
        EventPayload::ReasoningSummaryTextDone {
            item_id,
            summary_index,
            text,
            ..
        } => SessionEventData::SummaryDone {
            session_id,
            turn_id,
            output_index,
            item_id: item_id.clone(),
            summary_index: *summary_index,
            text: text.clone(),
        },
        _ => return None,
    };
    Some(event)
}

fn part_event(
    frame: &EventFrame,
    identity: &SessionTurnIdentity,
    output_index: u32,
) -> ExecutorResult<Option<SessionEventData>> {
    let session_id = identity.session_id.clone();
    let turn_id = identity.turn_id.clone();
    let event = match &frame.payload {
        _ if matches!(
            frame.event_type,
            SSEEventType::ContentPartAdded | SSEEventType::ContentPartDone
        ) =>
        {
            let ContentPart {
                item_id,
                content_index,
                part,
            } = deserialize_from_value(Value::Object(frame.wire.rest.clone()))?;
            if matches!(part, InputContent::ReasoningText(_)) {
                return Ok(None);
            }
            if frame.event_type == SSEEventType::ContentPartAdded {
                SessionEventData::ContentAdded {
                    session_id,
                    turn_id,
                    output_index,
                    item_id,
                    content_index,
                    part,
                }
            } else {
                SessionEventData::ContentDone {
                    session_id,
                    turn_id,
                    output_index,
                    item_id,
                    content_index,
                    part,
                }
            }
        }
        _ if matches!(
            frame.event_type,
            SSEEventType::ReasoningSummaryPartAdded | SSEEventType::ReasoningSummaryPartDone
        ) =>
        {
            let SummaryPart {
                item_id,
                summary_index,
                part,
            } = deserialize_from_value(Value::Object(frame.wire.rest.clone()))?;
            if frame.event_type == SSEEventType::ReasoningSummaryPartAdded {
                SessionEventData::SummaryPartAdded {
                    session_id,
                    turn_id,
                    output_index,
                    item_id,
                    summary_index,
                    part,
                }
            } else {
                SessionEventData::SummaryPartDone {
                    session_id,
                    turn_id,
                    output_index,
                    item_id,
                    summary_index,
                    part,
                }
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(event))
}

#[derive(Deserialize)]
struct ContentPart {
    item_id: String,
    content_index: u32,
    part: InputContent,
}

#[derive(Deserialize)]
struct SummaryPart {
    item_id: String,
    summary_index: u32,
    part: ReasoningSummaryContent,
}

fn missing_item() -> ExecutorError {
    ExecutorError::StreamError("session event has no output item".into())
}
fn checked_index(index: usize) -> ExecutorResult<u32> {
    u32::try_from(index).map_err(|_| ExecutorError::StreamError("session output index overflow".into()))
}

impl StreamRelay {
    /// Complete a gateway-executed function at its existing output index. Its answer is
    /// an input item, just like an answer submitted by a client.
    pub(in crate::executor) fn complete_function(
        &self,
        local: u32,
        call: &FunctionToolCall,
        result: &FunctionToolResultMessage,
    ) -> ExecutorResult<()> {
        let RelaySink::Session(session) = &self.sink else {
            return Ok(());
        };
        let identity = &session.identity;
        let source = AgentRoundId {
            agent: AgentIdentity::root(),
            round: 0,
        };
        let index = session.addresses.index(&source, u64::from(local))?;
        let call = SessionItem::from_output(OutputItem::FunctionCall(call.clone()), &identity.turn_id)
            .map_err(|error| ExecutorError::StreamError(error.to_string()))?
            .ok_or_else(missing_item)?;
        session.channel.emit(SessionEventData::ItemDone {
            session_id: identity.session_id.clone(),
            turn_id: identity.turn_id.clone(),
            output_index: Some(checked_index(index)?),
            item: call,
        })?;
        let output = SessionItem::from_canonical(
            InOutItem::Input(InputItem::FunctionCallOutput(result.clone())),
            &identity.turn_id,
        )
        .map_err(|error| ExecutorError::StreamError(error.to_string()))?
        .ok_or_else(missing_item)?;
        session.channel.emit(SessionEventData::ItemAdded {
            session_id: identity.session_id.clone(),
            turn_id: identity.turn_id.clone(),
            output_index: None,
            item: output,
        })
    }
}
