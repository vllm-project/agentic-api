mod item;
pub use item::SSEItemType;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::types::io::{AgentAttribution, AgentMessageContent, OutputItem, ResponseUsage};
use crate::types::websocket::SteeringEvent;

/// Classification of SSE event types from the Responses API.
///
/// Covers both the `OpenAI` and vLLM wire formats (e.g. `response.done` vs
/// `response.completed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SSEEventType {
    // Response lifecycle
    ResponseCreated,
    ResponseInProgress,
    ResponseCompleted,
    ResponseFailed,
    ResponseIncomplete,
    /// Response-level liveness, with no output-item or agent lifecycle transition.
    Keepalive,

    // Local steering controls; no response or output-item lifecycle transition.
    ResponseSteerAccepted,
    ResponseSteerPending,
    ResponseSteerFailed,

    // Output item lifecycle
    OutputItemAdded,
    OutputItemDone,

    // Text content
    OutputTextDelta,
    OutputTextDone,
    ContentPartAdded,
    ContentPartDone,

    // Function calls
    FunctionCallArgumentsDelta,
    FunctionCallArgumentsDone,
    CustomToolCallInputDelta,
    CustomToolCallInputDone,
    ShellCallCommandAdded,
    ShellCallCommandDelta,
    ShellCallCommandDone,

    // Reasoning
    ReasoningTextDelta,
    ReasoningTextDone,
    ReasoningPartAdded,
    ReasoningPartDone,
    ReasoningSummaryPartAdded,
    ReasoningSummaryPartDone,
    ReasoningSummaryTextDelta,
    ReasoningSummaryTextDone,

    // Built-in tool calls
    FileSearchCallInProgress,
    FileSearchCallSearching,
    FileSearchCallCompleted,
    WebSearchCallInProgress,
    WebSearchCallSearching,
    WebSearchCallCompleted,
    CodeInterpreterCallInProgress,
    CodeInterpreterCallCodeDelta,
    CodeInterpreterCallCodeDone,
    CodeInterpreterCallInterpreting,
    CodeInterpreterCallCompleted,
    McpCallInProgress,
    McpCallArgumentsDelta,
    McpCallArgumentsDone,
    McpCallCompleted,
    McpCallFailed,
    McpListToolsInProgress,
    McpListToolsCompleted,
    McpListToolsFailed,

    // Catch-all for unrecognized events
    Other,
}

impl From<&SteeringEvent> for SSEEventType {
    fn from(event: &SteeringEvent) -> Self {
        match event {
            SteeringEvent::Accepted { .. } => Self::ResponseSteerAccepted,
            SteeringEvent::Pending { .. } => Self::ResponseSteerPending,
            SteeringEvent::Failed { .. } => Self::ResponseSteerFailed,
        }
    }
}

impl From<&str> for SSEEventType {
    fn from(value: &str) -> Self {
        match value {
            "response.created" => Self::ResponseCreated,
            "response.in_progress" => Self::ResponseInProgress,
            "response.completed" | "response.done" => Self::ResponseCompleted,
            "response.failed" => Self::ResponseFailed,
            "response.incomplete" => Self::ResponseIncomplete,
            "keepalive" => Self::Keepalive,
            "response.steer.accepted" => Self::ResponseSteerAccepted,
            "response.steer.pending" => Self::ResponseSteerPending,
            "response.steer.failed" => Self::ResponseSteerFailed,
            "response.output_item.added" => Self::OutputItemAdded,
            "response.output_item.done" => Self::OutputItemDone,
            "response.output_text.delta" => Self::OutputTextDelta,
            "response.output_text.done" => Self::OutputTextDone,
            "response.content_part.added" => Self::ContentPartAdded,
            "response.content_part.done" => Self::ContentPartDone,
            "response.function_call_arguments.delta" => Self::FunctionCallArgumentsDelta,
            "response.function_call_arguments.done" => Self::FunctionCallArgumentsDone,
            "response.custom_tool_call_input.delta" => Self::CustomToolCallInputDelta,
            "response.custom_tool_call_input.done" => Self::CustomToolCallInputDone,
            "response.shell_call_command.added" => Self::ShellCallCommandAdded,
            "response.shell_call_command.delta" => Self::ShellCallCommandDelta,
            "response.shell_call_command.done" => Self::ShellCallCommandDone,
            "response.reasoning_text.delta" => Self::ReasoningTextDelta,
            "response.reasoning_text.done" => Self::ReasoningTextDone,
            "response.reasoning_summary_part.added" => Self::ReasoningSummaryPartAdded,
            "response.reasoning_summary_part.done" => Self::ReasoningSummaryPartDone,
            "response.reasoning_part.added" => Self::ReasoningPartAdded,
            "response.reasoning_part.done" => Self::ReasoningPartDone,
            "response.reasoning_summary_text.delta" => Self::ReasoningSummaryTextDelta,
            "response.reasoning_summary_text.done" => Self::ReasoningSummaryTextDone,
            "response.file_search_call.in_progress" => Self::FileSearchCallInProgress,
            "response.file_search_call.searching" => Self::FileSearchCallSearching,
            "response.file_search_call.completed" => Self::FileSearchCallCompleted,
            "response.web_search_call.in_progress" => Self::WebSearchCallInProgress,
            "response.web_search_call.searching" => Self::WebSearchCallSearching,
            "response.web_search_call.completed" => Self::WebSearchCallCompleted,
            "response.code_interpreter_call.in_progress" => Self::CodeInterpreterCallInProgress,
            "response.code_interpreter_call_code.delta" => Self::CodeInterpreterCallCodeDelta,
            "response.code_interpreter_call_code.done" => Self::CodeInterpreterCallCodeDone,
            "response.code_interpreter_call.interpreting" => Self::CodeInterpreterCallInterpreting,
            "response.code_interpreter_call.completed" => Self::CodeInterpreterCallCompleted,
            "response.mcp_call.in_progress" => SSEEventType::McpCallInProgress,
            "response.mcp_call_arguments.delta" => SSEEventType::McpCallArgumentsDelta,
            "response.mcp_call_arguments.done" => SSEEventType::McpCallArgumentsDone,
            "response.mcp_call.completed" => SSEEventType::McpCallCompleted,
            "response.mcp_call.failed" => SSEEventType::McpCallFailed,
            "response.mcp_list_tools.in_progress" => SSEEventType::McpListToolsInProgress,
            "response.mcp_list_tools.completed" => SSEEventType::McpListToolsCompleted,
            "response.mcp_list_tools.failed" => SSEEventType::McpListToolsFailed,
            _ => Self::Other,
        }
    }
}

impl TryFrom<SSEEventType> for &'static str {
    type Error = ();

    fn try_from(value: SSEEventType) -> Result<Self, Self::Error> {
        match value {
            SSEEventType::ResponseCreated => Ok("response.created"),
            SSEEventType::ResponseInProgress => Ok("response.in_progress"),
            SSEEventType::ResponseCompleted => Ok("response.completed"),
            SSEEventType::ResponseFailed => Ok("response.failed"),
            SSEEventType::ResponseIncomplete => Ok("response.incomplete"),
            SSEEventType::Keepalive => Ok("keepalive"),
            SSEEventType::ResponseSteerAccepted => Ok("response.steer.accepted"),
            SSEEventType::ResponseSteerPending => Ok("response.steer.pending"),
            SSEEventType::ResponseSteerFailed => Ok("response.steer.failed"),
            SSEEventType::OutputItemAdded => Ok("response.output_item.added"),
            SSEEventType::OutputItemDone => Ok("response.output_item.done"),
            SSEEventType::OutputTextDelta => Ok("response.output_text.delta"),
            SSEEventType::OutputTextDone => Ok("response.output_text.done"),
            SSEEventType::ContentPartAdded => Ok("response.content_part.added"),
            SSEEventType::ContentPartDone => Ok("response.content_part.done"),
            SSEEventType::FunctionCallArgumentsDelta => Ok("response.function_call_arguments.delta"),
            SSEEventType::FunctionCallArgumentsDone => Ok("response.function_call_arguments.done"),
            SSEEventType::CustomToolCallInputDelta => Ok("response.custom_tool_call_input.delta"),
            SSEEventType::CustomToolCallInputDone => Ok("response.custom_tool_call_input.done"),
            SSEEventType::ShellCallCommandAdded => Ok("response.shell_call_command.added"),
            SSEEventType::ShellCallCommandDelta => Ok("response.shell_call_command.delta"),
            SSEEventType::ShellCallCommandDone => Ok("response.shell_call_command.done"),
            SSEEventType::ReasoningTextDelta => Ok("response.reasoning_text.delta"),
            SSEEventType::ReasoningTextDone => Ok("response.reasoning_text.done"),
            SSEEventType::ReasoningSummaryPartAdded => Ok("response.reasoning_summary_part.added"),
            SSEEventType::ReasoningSummaryPartDone => Ok("response.reasoning_summary_part.done"),
            SSEEventType::ReasoningPartAdded => Ok("response.reasoning_part.added"),
            SSEEventType::ReasoningPartDone => Ok("response.reasoning_part.done"),
            SSEEventType::ReasoningSummaryTextDelta => Ok("response.reasoning_summary_text.delta"),
            SSEEventType::ReasoningSummaryTextDone => Ok("response.reasoning_summary_text.done"),
            SSEEventType::FileSearchCallInProgress => Ok("response.file_search_call.in_progress"),
            SSEEventType::FileSearchCallSearching => Ok("response.file_search_call.searching"),
            SSEEventType::FileSearchCallCompleted => Ok("response.file_search_call.completed"),
            SSEEventType::WebSearchCallInProgress => Ok("response.web_search_call.in_progress"),
            SSEEventType::WebSearchCallSearching => Ok("response.web_search_call.searching"),
            SSEEventType::WebSearchCallCompleted => Ok("response.web_search_call.completed"),
            SSEEventType::CodeInterpreterCallInProgress => Ok("response.code_interpreter_call.in_progress"),
            SSEEventType::CodeInterpreterCallCodeDelta => Ok("response.code_interpreter_call_code.delta"),
            SSEEventType::CodeInterpreterCallCodeDone => Ok("response.code_interpreter_call_code.done"),
            SSEEventType::CodeInterpreterCallInterpreting => Ok("response.code_interpreter_call.interpreting"),
            SSEEventType::CodeInterpreterCallCompleted => Ok("response.code_interpreter_call.completed"),
            SSEEventType::McpCallInProgress => Ok("response.mcp_call.in_progress"),
            SSEEventType::McpCallArgumentsDelta => Ok("response.mcp_call_arguments.delta"),
            SSEEventType::McpCallArgumentsDone => Ok("response.mcp_call_arguments.done"),
            SSEEventType::McpCallCompleted => Ok("response.mcp_call.completed"),
            SSEEventType::McpCallFailed => Ok("response.mcp_call.failed"),
            SSEEventType::McpListToolsInProgress => Ok("response.mcp_list_tools.in_progress"),
            SSEEventType::McpListToolsCompleted => Ok("response.mcp_list_tools.completed"),
            SSEEventType::McpListToolsFailed => Ok("response.mcp_list_tools.failed"),
            SSEEventType::Other => Err(()),
        }
    }
}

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
    /// `response.created` / `response.completed` / `response.failed` /
    /// `response.incomplete` / `response.in_progress`
    Response {
        id: String,
        status: String,
        usage: Option<ResponseUsage>,
        service_tier: Option<String>,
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
