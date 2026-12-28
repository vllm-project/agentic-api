mod item;
pub use item::SSEItemType;

use serde::{Deserialize, Serialize, ser::Error as _};
use serde_json::{Map, Value};

use crate::types::agent_sessions::SessionEventData;
use crate::types::io::{AgentAttribution, AgentMessageContent, OutputItem, ResponseUsage};
use crate::types::request_response::ResponseSampling;
mod event;
pub use event::SSEEventType;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireEvent {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub event_type: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_sequence_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub sequence_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_index: Option<u64>,
    /// Event attribution is independent of attribution on an embedded output item.
    /// Omission never implies `/root` and must not fill in missing item attribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentAttribution>,
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}

// Some upstreams use negative integer sentinels for an unspecified sequence.
// Preserve the full u64 range; client numbering belongs to the stream relay.
fn deserialize_sequence_number<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<i128>::deserialize(deserializer).map(|value| value.and_then(|number| u64::try_from(number).ok()))
}

impl WireEvent {
    #[must_use]
    pub fn new(event_type: impl Into<String>) -> Self {
        Self {
            event_type: Some(event_type.into()),
            sequence_number: None,
            output_index: None,
            agent: None,
            rest: Map::new(),
        }
    }
}

/// One command's incremental lifecycle within a shell output item.
#[derive(Debug, Clone)]
pub enum ShellCommandUpdate {
    Added(String),
    Delta(String),
    Done(String),
}

/// Typed payload extracted from an SSE event's JSON data.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum EventPayload {
    /// Typed session envelopes; text/content events reuse the payloads below.
    Session(Box<SessionEventData>),

    /// `response.created` / `response.completed` / `response.failed` /
    /// `response.incomplete` / `response.in_progress`
    Response {
        id: String,
        status: String,
        usage: Option<ResponseUsage>,
        service_tier: Option<String>,
        sampling: ResponseSampling,
    },

    /// `response.output_item.added`
    OutputItemAdded {
        item_id: String,
        item_type: SSEItemType,
        output_index: Option<u32>,
        name: Option<String>,
        namespace: Option<String>,
        call_id: Option<String>,
        /// Initial snapshot for message, shell, and collaboration items, whose fields are
        /// needed before their incremental or completion events arrive.
        initial_item: Option<Box<OutputItem>>,
    },

    /// `response.output_item.done`
    OutputItemDone {
        item_id: String,
        item_type: SSEItemType,
        output_index: Option<u32>,
        item: Value,
    },

    /// A completed content part. The accumulator resolves its owning message or
    /// `agent_message` by output index and item ID, not by the content part's type.
    ContentPartDone {
        item_id: String,
        output_index: Option<u32>,
        content_index: u32,
        part: AgentMessageContent,
    },

    /// `response.output_text.delta`
    TextDelta {
        delta: String,
        item_id: String,
        output_index: Option<u32>,
        content_index: u32,
    },

    /// `response.output_text.done`
    TextDone {
        text: String,
        item_id: String,
        output_index: Option<u32>,
        content_index: u32,
    },

    /// `response.function_call_arguments.delta`
    FunctionCallArgsDelta {
        delta: String,
        call_id: Option<String>,
        item_id: String,
        output_index: Option<u32>,
    },

    /// `response.function_call_arguments.done`
    FunctionCallArgsDone {
        arguments: String,
        call_id: Option<String>,
        item_id: String,
        name: String,
        output_index: Option<u32>,
    },

    /// `response.custom_tool_call_input.delta`
    ShellCallCommand {
        item_id: String,
        output_index: u32,
        command_index: u32,
        update: ShellCommandUpdate,
    },
    CustomToolCallInputDelta {
        delta: String,
        item_id: String,
        output_index: Option<u32>,
    },

    /// `response.custom_tool_call_input.done`
    CustomToolCallInputDone {
        input: String,
        item_id: String,
        output_index: Option<u32>,
    },

    /// `response.reasoning_text.delta`
    ReasoningTextDelta {
        delta: String,
        item_id: String,
        output_index: Option<u32>,
        content_index: u32,
    },

    /// `response.reasoning_text.done`
    ReasoningTextDone {
        text: String,
        item_id: String,
        output_index: Option<u32>,
        content_index: u32,
    },

    /// `response.reasoning_summary_text.delta`
    ReasoningSummaryTextDelta {
        delta: String,
        item_id: String,
        output_index: Option<u32>,
        summary_index: u32,
    },

    /// `response.reasoning_summary_text.done`
    ReasoningSummaryTextDone {
        text: String,
        item_id: String,
        output_index: Option<u32>,
        summary_index: u32,
    },

    /// Events we classify but don't deeply parse yet.
    Raw(Value),

    /// No meaningful payload (e.g. unparseable content).
    None,
}

/// A normalized SSE event frame — the output of [`normalize_sse_line`].
///
/// [`normalize_sse_line`]: crate::events::normalize::normalize_sse_line
#[derive(Debug, Clone)]
pub struct EventFrame {
    pub event_type: SSEEventType,
    pub payload: EventPayload,
    pub wire: WireEvent,
}

impl EventFrame {
    /// Build a local item-added event from its canonical item, without reparsing serialized data.
    /// Protocol-specific incremental fields are formatted only when delivering the event.
    ///
    /// # Errors
    /// Returns an error for an unknown item or a serialization failure.
    pub(crate) fn output_item_added(item: &OutputItem, output_index: u32) -> Result<Self, serde_json::Error> {
        let item_type = SSEItemType::try_from(item)
            .map_err(|()| serde_json::Error::custom("cannot present an unknown output item"))?;
        let (name, namespace, call_id) = match item {
            OutputItem::FunctionCall(call) => (
                Some(call.name.clone()),
                call.namespace.clone(),
                Some(call.call_id.clone()),
            ),
            OutputItem::CustomToolCall(call) => (Some(call.name.clone()), None, Some(call.call_id.clone())),
            OutputItem::McpCall(call) => (Some(call.name.clone()), None, None),
            OutputItem::ToolSearchCall(call) => (None, None, call.call_id.clone()),
            OutputItem::ToolSearchOutput(output) => (None, None, output.call_id.clone()),
            OutputItem::ShellCall(call) => (None, None, Some(call.call_id.clone())),
            OutputItem::ComputerCall(call) => (None, None, Some(call.call_id.clone())),
            _ => (None, None, None),
        };
        let mut fields = Map::new();
        fields.insert("item".into(), serde_json::to_value(item)?);
        let mut frame = Self::synthetic(SSEEventType::OutputItemAdded, fields)
            .ok_or_else(|| serde_json::Error::custom("item-added event has no wire representation"))?;
        frame.wire.output_index = Some(u64::from(output_index));
        frame.payload = EventPayload::OutputItemAdded {
            item_id: item.id().unwrap_or_default().to_owned(),
            item_type,
            output_index: Some(output_index),
            name,
            namespace,
            call_id,
            initial_item: Some(Box::new(item.clone())),
        };
        Ok(frame)
    }

    /// The supplied item index, retaining absence until ingestion resolves it.
    pub(crate) fn output_index(&self) -> Option<u32> {
        match &self.payload {
            EventPayload::OutputItemAdded { output_index, .. }
            | EventPayload::OutputItemDone { output_index, .. }
            | EventPayload::ContentPartDone { output_index, .. }
            | EventPayload::TextDelta { output_index, .. }
            | EventPayload::TextDone { output_index, .. }
            | EventPayload::FunctionCallArgsDelta { output_index, .. }
            | EventPayload::FunctionCallArgsDone { output_index, .. }
            | EventPayload::CustomToolCallInputDelta { output_index, .. }
            | EventPayload::CustomToolCallInputDone { output_index, .. }
            | EventPayload::ReasoningTextDelta { output_index, .. }
            | EventPayload::ReasoningTextDone { output_index, .. }
            | EventPayload::ReasoningSummaryTextDelta { output_index, .. }
            | EventPayload::ReasoningSummaryTextDone { output_index, .. } => *output_index,
            _ => self.wire.output_index.and_then(|index| u32::try_from(index).ok()),
        }
    }

    /// Carries the ingestion-resolved index into folding and emitted wire data.
    pub(crate) fn set_output_index(&mut self, index: u32) {
        self.wire.output_index = Some(u64::from(index));
        match &mut self.payload {
            EventPayload::OutputItemAdded { output_index, .. }
            | EventPayload::OutputItemDone { output_index, .. }
            | EventPayload::ContentPartDone { output_index, .. }
            | EventPayload::TextDelta { output_index, .. }
            | EventPayload::TextDone { output_index, .. }
            | EventPayload::FunctionCallArgsDelta { output_index, .. }
            | EventPayload::FunctionCallArgsDone { output_index, .. }
            | EventPayload::CustomToolCallInputDelta { output_index, .. }
            | EventPayload::CustomToolCallInputDone { output_index, .. }
            | EventPayload::ReasoningTextDelta { output_index, .. }
            | EventPayload::ReasoningTextDone { output_index, .. }
            | EventPayload::ReasoningSummaryTextDelta { output_index, .. }
            | EventPayload::ReasoningSummaryTextDone { output_index, .. } => *output_index = Some(index),
            EventPayload::Raw(value) => {
                if let Some(object) = value.as_object_mut() {
                    object.insert("output_index".to_owned(), Value::from(index));
                }
            }
            _ => {}
        }
    }

    /// Keeps a completed item's typed and wire IDs aligned after ingestion backfills one.
    pub(crate) fn set_done_item_id(&mut self, id: &str) {
        let (EventPayload::OutputItemDone { item_id, item, .. }, Some(wire_item)) =
            (&mut self.payload, self.wire.rest.get_mut("item"))
        else {
            return;
        };
        let (Some(item), Some(wire_item)) = (item.as_object_mut(), wire_item.as_object_mut()) else {
            return;
        };
        item_id.clear();
        item_id.push_str(id);
        item.insert("id".to_owned(), Value::String(id.to_owned()));
        wire_item.insert("id".to_owned(), Value::String(id.to_owned()));
    }

    #[must_use]
    pub fn synthetic(event_type: SSEEventType, mut rest: Map<String, Value>) -> Option<Self> {
        let event_type_name = <&str>::try_from(event_type).ok()?;
        // Keep one representation of attribution even when a synthetic caller supplies
        // it with the other wire fields. Invalid attribution cannot become an unowned event.
        let agent: Option<AgentAttribution> = match rest.remove("agent") {
            None | Some(Value::Null) => None,
            Some(value) => Some(serde_json::from_value(value).ok()?),
        };
        let output_index = match rest.remove("output_index") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.as_u64()?),
        };
        Some(Self {
            event_type,
            payload: EventPayload::None,
            wire: WireEvent {
                event_type: Some(event_type_name.to_owned()),
                sequence_number: None,
                output_index,
                agent,
                rest,
            },
        })
    }

    #[must_use]
    pub fn sequence_number(&self) -> Option<u64> {
        self.wire.sequence_number
    }
}

#[cfg(test)]
mod tests {
    use super::{SSEEventType, SSEItemType};
    use crate::types::event::MessageStatus;
    use crate::types::io::{FunctionToolCall, OutputItem};

    #[test]
    fn sse_item_type_strictly_parses_known_wire_types() {
        assert_eq!("function_call".parse(), Ok(SSEItemType::FunctionCall));
        assert!("unsupported_item".parse::<SSEItemType>().is_err());
    }

    #[test]
    fn sse_item_type_is_derived_from_typed_output_items() {
        let item = OutputItem::FunctionCall(FunctionToolCall {
            async_execution: false,
            agent: None,
            id: "fc_1".to_owned(),
            call_id: "call_1".to_owned(),
            name: "lookup".to_owned(),
            namespace: None,
            arguments: "{}".to_owned(),
            status: MessageStatus::Completed,
        });

        assert_eq!(SSEItemType::try_from(&item), Ok(SSEItemType::FunctionCall));
        assert!(SSEItemType::try_from(&OutputItem::Unknown).is_err());
    }

    #[test]
    fn sse_event_type_wire_names_round_trip() {
        for event_type in [
            SSEEventType::ResponseCreated,
            SSEEventType::ResponseInProgress,
            SSEEventType::ResponseCompleted,
            SSEEventType::ResponseFailed,
            SSEEventType::ResponseIncomplete,
            SSEEventType::Keepalive,
            SSEEventType::ResponseSteerAccepted,
            SSEEventType::ResponseSteerPending,
            SSEEventType::ResponseSteerFailed,
            SSEEventType::OutputItemAdded,
            SSEEventType::OutputItemDone,
            SSEEventType::OutputTextDelta,
            SSEEventType::OutputTextDone,
            SSEEventType::ContentPartAdded,
            SSEEventType::ContentPartDone,
            SSEEventType::FunctionCallArgumentsDelta,
            SSEEventType::FunctionCallArgumentsDone,
            SSEEventType::CustomToolCallInputDelta,
            SSEEventType::CustomToolCallInputDone,
            SSEEventType::ShellCallCommandAdded,
            SSEEventType::ShellCallCommandDelta,
            SSEEventType::ShellCallCommandDone,
            SSEEventType::ReasoningTextDelta,
            SSEEventType::ReasoningTextDone,
            SSEEventType::ReasoningSummaryPartAdded,
            SSEEventType::ReasoningSummaryPartDone,
            SSEEventType::ReasoningPartAdded,
            SSEEventType::ReasoningPartDone,
            SSEEventType::ReasoningSummaryTextDelta,
            SSEEventType::ReasoningSummaryTextDone,
            SSEEventType::FileSearchCallInProgress,
            SSEEventType::FileSearchCallSearching,
            SSEEventType::FileSearchCallCompleted,
            SSEEventType::WebSearchCallInProgress,
            SSEEventType::WebSearchCallSearching,
            SSEEventType::WebSearchCallCompleted,
            SSEEventType::CodeInterpreterCallInProgress,
            SSEEventType::CodeInterpreterCallCodeDelta,
            SSEEventType::CodeInterpreterCallCodeDone,
            SSEEventType::CodeInterpreterCallInterpreting,
            SSEEventType::CodeInterpreterCallCompleted,
            SSEEventType::McpCallInProgress,
            SSEEventType::McpCallArgumentsDelta,
            SSEEventType::McpCallArgumentsDone,
            SSEEventType::McpCallCompleted,
            SSEEventType::McpCallFailed,
            SSEEventType::McpListToolsInProgress,
            SSEEventType::McpListToolsCompleted,
            SSEEventType::McpListToolsFailed,
        ] {
            let wire_name = <&str>::try_from(event_type).expect("known event type has a wire name");
            assert_eq!(SSEEventType::from(wire_name), event_type);
        }
        assert!(<&str>::try_from(SSEEventType::Other).is_err());
    }
}
