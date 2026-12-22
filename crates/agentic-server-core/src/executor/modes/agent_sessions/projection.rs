//! Presentation of already-normalized Responses events as managed-session events.

use crate::utils::common::deserialize_from_str;

use std::collections::HashMap;

use super::runtime::SessionChannel;
use super::{SessionError, SessionResult};
use crate::events::{EventFrame, EventPayload, SSEEventType, normalize_sse_line};
use crate::types::agent_sessions::items::{SessionFunctionStatus, SessionItemData};
use crate::types::agent_sessions::{SessionContent, SessionEventData, SessionItem};
use crate::types::io::OutputItem;
use crate::types::io::reasoning::ReasoningSummaryContent;
use crate::types::request_response::ResponsePayload;
use crate::utils::common::deserialize_from_value;
use serde_json::Value;

pub(super) struct SessionProjection {
    session_id: String,
    turn_id: String,
    indexes: HashMap<u32, u32>,
    next_output: u32,
    calls: HashMap<String, (u32, SessionItem, String)>,
    pending_mcp: HashMap<u32, SessionItem>,
}

impl SessionProjection {
    pub(super) fn new(session_id: &str, turn_id: &str) -> Self {
        Self {
            session_id: session_id.into(),
            turn_id: turn_id.into(),
            indexes: HashMap::new(),
            next_output: 0,
            calls: HashMap::new(),
            pending_mcp: HashMap::new(),
        }
    }

    pub(super) fn item(&self, item: OutputItem) -> SessionResult<Option<SessionItem>> {
        Ok(SessionItem::from_output(item, &self.turn_id)?)
    }

    pub(super) fn complete_call(
        &mut self,
        call_id: &str,
        success: bool,
        channel: &SessionChannel,
    ) -> SessionResult<String> {
        let (index, mut item, source) = self.calls.remove(call_id).ok_or(SessionError::Unavailable)?;
        if let SessionItemData::FunctionCall { status, .. } = &mut item.data {
            *status = if success {
                SessionFunctionStatus::Completed
            } else {
                SessionFunctionStatus::Failed
            };
        }
        channel.emit(SessionEventData::ItemDone {
            session_id: self.session_id.clone(),
            turn_id: self.turn_id.clone(),
            output_index: Some(index),
            item,
        })?;
        Ok(source)
    }

    pub(super) fn project(&mut self, line: &str, channel: &SessionChannel) -> SessionResult<Option<ResponsePayload>> {
        let Some(mut frame) = normalize_sse_line(line) else {
            return Ok(None);
        };
        let session_id = self.session_id.clone();
        let turn_id = self.turn_id.clone();
        let event = match frame.payload {
            EventPayload::OutputItemAdded { .. } | EventPayload::OutputItemDone { .. } => {
                if let Some(event) = self.output_event(frame)? {
                    channel.emit(event)?;
                }
                return Ok(None);
            }
            EventPayload::TextDelta {
                delta,
                item_id,
                output_index,
                content_index,
            } => {
                let Some(index) = output_index.and_then(|index| self.indexes.get(&index)).copied() else {
                    return Ok(None);
                };
                SessionEventData::TextDelta {
                    session_id,
                    turn_id,
                    item_id,
                    output_index: index,
                    content_index,
                    delta,
                }
            }
            EventPayload::TextDone {
                text,
                item_id,
                output_index,
                content_index,
            } => {
                let Some(index) = output_index.and_then(|index| self.indexes.get(&index)).copied() else {
                    return Ok(None);
                };
                SessionEventData::TextDone {
                    session_id,
                    turn_id,
                    item_id,
                    output_index: index,
                    content_index,
                    text,
                }
            }
            _ if matches!(
                frame.event_type,
                SSEEventType::ReasoningSummaryTextDelta
                    | SSEEventType::ReasoningSummaryTextDone
                    | SSEEventType::ReasoningSummaryPartAdded
                    | SSEEventType::ReasoningSummaryPartDone
            ) =>
            {
                if let Some(event) = self.summary_event(frame)? {
                    channel.emit(event)?;
                }
                return Ok(None);
            }
            _ if frame.event_type == SSEEventType::McpCallArgumentsDone => self.mcp_event(frame)?,
            _ if matches!(
                frame.event_type,
                SSEEventType::ContentPartAdded | SSEEventType::ContentPartDone
            ) =>
            {
                if let Some(event) = self.content_event(frame)? {
                    channel.emit(event)?;
                }
                return Ok(None);
            }
            _ if frame.event_type == SSEEventType::ResponseCompleted => {
                let response =
                    deserialize_from_value(frame.wire.rest.remove("response").ok_or(SessionError::Unavailable)?)?;
                return Ok(Some(response));
            }
            _ if matches!(
                frame.event_type,
                SSEEventType::ResponseFailed | SSEEventType::ResponseIncomplete
            ) =>
            {
                return Err(SessionError::Unavailable);
            }
            _ => return Ok(None),
        };
        channel.emit(event)?;
        Ok(None)
    }
    fn summary_event(&self, frame: EventFrame) -> SessionResult<Option<SessionEventData>> {
        let Some(output_index) = frame.output_index().and_then(|index| self.indexes.get(&index)).copied() else {
            return Ok(None);
        };
        let session_id = self.session_id.clone();
        let turn_id = self.turn_id.clone();
        let event = match frame.payload {
            EventPayload::ReasoningSummaryTextDelta {
                item_id,
                summary_index,
                delta,
                ..
            } => SessionEventData::SummaryDelta {
                session_id,
                turn_id,
                item_id,
                output_index,
                summary_index,
                delta,
            },
            EventPayload::ReasoningSummaryTextDone {
                item_id,
                summary_index,
                text,
                ..
            } => SessionEventData::SummaryDone {
                session_id,
                turn_id,
                item_id,
                output_index,
                summary_index,
                text,
            },
            _ => {
                #[derive(serde::Deserialize)]
                struct SummaryPart {
                    item_id: String,
                    summary_index: u32,
                    part: ReasoningSummaryContent,
                }
                let SummaryPart {
                    item_id,
                    summary_index,
                    part,
                } = deserialize_from_value(Value::Object(frame.wire.rest))?;
                if frame.event_type == SSEEventType::ReasoningSummaryPartAdded {
                    SessionEventData::SummaryPartAdded {
                        session_id,
                        turn_id,
                        item_id,
                        output_index,
                        summary_index,
                        part,
                    }
                } else {
                    SessionEventData::SummaryPartDone {
                        session_id,
                        turn_id,
                        item_id,
                        output_index,
                        summary_index,
                        part,
                    }
                }
            }
        };
        Ok(Some(event))
    }

    fn output_event(&mut self, mut frame: EventFrame) -> SessionResult<Option<SessionEventData>> {
        let session_id = self.session_id.clone();
        let turn_id = self.turn_id.clone();
        let event = match frame.payload {
            EventPayload::OutputItemAdded { ref output_index, .. } => {
                let output = deserialize_from_value(frame.wire.rest.remove("item").ok_or(SessionError::Unavailable)?)?;
                if matches!(output, OutputItem::FunctionCall(_)) {
                    return Ok(None);
                }
                let Some(item) = self.item(output)? else {
                    return Ok(None);
                };
                let original = output_index.ok_or(SessionError::Unavailable)?;
                if matches!(item.data, SessionItemData::McpCall { .. }) {
                    self.pending_mcp.insert(original, item);
                    return Ok(None);
                }
                let index = self.next_output;
                self.next_output = self.next_output.checked_add(1).ok_or(SessionError::Unavailable)?;
                self.indexes.insert(original, index);
                SessionEventData::ItemAdded {
                    session_id,
                    turn_id,
                    output_index: Some(index),
                    item,
                }
            }
            EventPayload::OutputItemDone { output_index, item, .. } => {
                let output: OutputItem = deserialize_from_value(item)?;
                let source = output.id().map(str::to_owned);
                let Some(mut item) = self.item(output)? else {
                    return Ok(None);
                };
                if let SessionItemData::FunctionCall { call_id, status, .. } = &mut item.data {
                    let index = self.next_output;
                    self.next_output = index.checked_add(1).ok_or(SessionError::Unavailable)?;
                    *status = SessionFunctionStatus::InProgress;
                    self.calls.insert(
                        call_id.clone(),
                        (index, item.clone(), source.ok_or(SessionError::Unavailable)?),
                    );
                    SessionEventData::ItemAdded {
                        session_id,
                        turn_id,
                        output_index: Some(index),
                        item,
                    }
                } else {
                    let Some(index) = output_index.and_then(|index| self.indexes.get(&index)).copied() else {
                        return Ok(None);
                    };
                    SessionEventData::ItemDone {
                        session_id,
                        turn_id,
                        output_index: Some(index),
                        item,
                    }
                }
            }
            _ => return Ok(None),
        };
        Ok(Some(event))
    }
    fn mcp_event(&mut self, mut frame: EventFrame) -> SessionResult<SessionEventData> {
        let session_id = self.session_id.clone();
        let turn_id = self.turn_id.clone();

        let original = frame
            .wire
            .output_index
            .and_then(|index| u32::try_from(index).ok())
            .ok_or(SessionError::Unavailable)?;
        let mut item = self.pending_mcp.remove(&original).ok_or(SessionError::Unavailable)?;
        let arguments: String =
            deserialize_from_value(frame.wire.rest.remove("arguments").ok_or(SessionError::Unavailable)?)?;
        if let SessionItemData::McpCall { arguments: target, .. } = &mut item.data {
            *target = deserialize_from_str(&arguments)?;
        }
        let index = self.next_output;
        self.next_output = index.checked_add(1).ok_or(SessionError::Unavailable)?;
        self.indexes.insert(original, index);
        Ok(SessionEventData::ItemAdded {
            session_id,
            turn_id,
            output_index: Some(index),
            item,
        })
    }
    fn content_event(&self, mut frame: EventFrame) -> SessionResult<Option<SessionEventData>> {
        let session_id = self.session_id.clone();
        let turn_id = self.turn_id.clone();

        let Some(index) = frame
            .wire
            .output_index
            .and_then(|index| u32::try_from(index).ok())
            .and_then(|index| self.indexes.get(&index))
            .copied()
        else {
            return Ok(None);
        };
        let part: SessionContent =
            deserialize_from_value(frame.wire.rest.remove("part").ok_or(SessionError::Unavailable)?)?;
        let item_id = frame
            .wire
            .rest
            .remove("item_id")
            .and_then(|value| value.as_str().map(str::to_owned))
            .ok_or(SessionError::Unavailable)?;
        let content_index = frame
            .wire
            .rest
            .get("content_index")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or(SessionError::Unavailable)?;
        let event = if frame.event_type == SSEEventType::ContentPartAdded {
            SessionEventData::ContentAdded {
                session_id,
                turn_id,
                item_id,
                output_index: index,
                content_index,
                part,
            }
        } else {
            SessionEventData::ContentDone {
                session_id,
                turn_id,
                item_id,
                output_index: index,
                content_index,
                part,
            }
        };
        Ok(Some(event))
    }
}

#[cfg(test)]
mod tests {
    use super::super::runtime::SessionRuntime;
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    #[tokio::test]
    async fn reasoning_summaries_use_shared_normalization_and_omit_raw_reasoning() {
        let runtime = SessionRuntime::default();
        let channel = runtime.channel("sess_test", 4096);
        let mut subscription = channel.subscribe(false);
        let mut projection = SessionProjection::new("sess_test", "turn_test");
        let events = [
            json!({"type":"response.output_item.added", "output_index":0, "item":{"id":"rs_test", "type":"reasoning", "status":"in_progress", "summary":[]}}),
            json!({"type":"response.reasoning_text.delta", "output_index":0, "item_id":"rs_test", "content_index":0, "delta":"private test content"}),
            json!({"type":"response.reasoning_summary_part.added", "output_index":0, "item_id":"rs_test", "summary_index":0, "part":{"type":"summary_text", "text":""}}),
            json!({"type":"response.reasoning_summary_text.delta", "output_index":0, "item_id":"rs_test", "summary_index":0, "delta":"A public summary"}),
            json!({"type":"response.reasoning_summary_text.done", "output_index":0, "item_id":"rs_test", "summary_index":0, "text":"A public summary"}),
            json!({"type":"response.reasoning_summary_part.done", "output_index":0, "item_id":"rs_test", "summary_index":0, "part":{"type":"summary_text", "text":"A public summary"}}),
            json!({"type":"response.output_item.done", "output_index":0, "item":{"id":"rs_test", "type":"reasoning", "status":"completed", "summary":[{"type":"summary_text", "text":"A public summary"}]}}),
        ];
        for event in events {
            projection.project(&format!("data: {event}"), &channel).unwrap();
        }
        for kind in [
            "item.added",
            "reasoning_summary_part.added",
            "reasoning_summary_text.delta",
            "reasoning_summary_text.done",
            "reasoning_summary_part.done",
            "item.done",
        ] {
            let event = subscription.next().await.unwrap().unwrap();
            assert_eq!(event.data.event_type(), format!("agent.session.turn.{kind}"));
            assert!(
                !serde_json::to_string(event.as_ref())
                    .unwrap()
                    .contains("private test content")
            );
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(10), subscription.next())
                .await
                .is_err()
        );
    }
}
