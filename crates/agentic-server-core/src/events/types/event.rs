//! Shared classification and wire names for streaming protocols.

use crate::types::agent_sessions::SessionEventData;
use crate::types::websocket::SteeringEvent;

/// Classification of SSE event types from Responses and Agents Sessions.
///
/// Covers both the `OpenAI` and vLLM wire formats (e.g. `response.done` vs
/// `response.completed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SSEEventType {
    Error,
    // Managed session and turn lifecycle. Item envelopes carry session-specific shapes.
    SessionCreated,
    SessionSubagentCreated,
    SessionInProgress,
    SessionIdle,
    SessionRequiresAction,
    SessionTurnCreated,
    SessionTurnInProgress,
    SessionTurnCompleted,
    SessionTurnFailed,
    SessionTurnCancelled,
    SessionItemAdded,
    SessionItemDone,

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
            "error" => Self::Error,
            "agent.session.created" => Self::SessionCreated,
            "agent.session.subagent.created" => Self::SessionSubagentCreated,
            "agent.session.in_progress" => Self::SessionInProgress,
            "agent.session.idle" => Self::SessionIdle,
            "agent.session.requires_action" => Self::SessionRequiresAction,
            "agent.session.turn.created" => Self::SessionTurnCreated,
            "agent.session.turn.in_progress" => Self::SessionTurnInProgress,
            "agent.session.turn.completed" => Self::SessionTurnCompleted,
            "agent.session.turn.failed" => Self::SessionTurnFailed,
            "agent.session.turn.cancelled" => Self::SessionTurnCancelled,
            "agent.session.turn.item.added" => Self::SessionItemAdded,
            "agent.session.turn.item.done" => Self::SessionItemDone,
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
            "response.output_text.delta" | "agent.session.turn.output_text.delta" => Self::OutputTextDelta,
            "response.output_text.done" | "agent.session.turn.output_text.done" => Self::OutputTextDone,
            "response.content_part.added" | "agent.session.turn.content_part.added" => Self::ContentPartAdded,
            "response.content_part.done" | "agent.session.turn.content_part.done" => Self::ContentPartDone,
            "response.function_call_arguments.delta" => Self::FunctionCallArgumentsDelta,
            "response.function_call_arguments.done" => Self::FunctionCallArgumentsDone,
            "response.custom_tool_call_input.delta" => Self::CustomToolCallInputDelta,
            "response.custom_tool_call_input.done" => Self::CustomToolCallInputDone,
            "response.shell_call_command.added" => Self::ShellCallCommandAdded,
            "response.shell_call_command.delta" => Self::ShellCallCommandDelta,
            "response.shell_call_command.done" => Self::ShellCallCommandDone,
            "response.reasoning_text.delta" => Self::ReasoningTextDelta,
            "response.reasoning_text.done" => Self::ReasoningTextDone,
            "response.reasoning_summary_part.added" | "agent.session.turn.reasoning_summary_part.added" => {
                Self::ReasoningSummaryPartAdded
            }
            "response.reasoning_summary_part.done" | "agent.session.turn.reasoning_summary_part.done" => {
                Self::ReasoningSummaryPartDone
            }
            "response.reasoning_part.added" => Self::ReasoningPartAdded,
            "response.reasoning_part.done" => Self::ReasoningPartDone,
            "response.reasoning_summary_text.delta" | "agent.session.turn.reasoning_summary_text.delta" => {
                Self::ReasoningSummaryTextDelta
            }
            "response.reasoning_summary_text.done" | "agent.session.turn.reasoning_summary_text.done" => {
                Self::ReasoningSummaryTextDone
            }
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
            SSEEventType::Error => Ok("error"),
            SSEEventType::SessionCreated => Ok("agent.session.created"),
            SSEEventType::SessionSubagentCreated => Ok("agent.session.subagent.created"),
            SSEEventType::SessionInProgress => Ok("agent.session.in_progress"),
            SSEEventType::SessionIdle => Ok("agent.session.idle"),
            SSEEventType::SessionRequiresAction => Ok("agent.session.requires_action"),
            SSEEventType::SessionTurnCreated => Ok("agent.session.turn.created"),
            SSEEventType::SessionTurnInProgress => Ok("agent.session.turn.in_progress"),
            SSEEventType::SessionTurnCompleted => Ok("agent.session.turn.completed"),
            SSEEventType::SessionTurnFailed => Ok("agent.session.turn.failed"),
            SSEEventType::SessionTurnCancelled => Ok("agent.session.turn.cancelled"),
            SSEEventType::SessionItemAdded => Ok("agent.session.turn.item.added"),
            SSEEventType::SessionItemDone => Ok("agent.session.turn.item.done"),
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

impl SSEEventType {
    /// Agents wire name for a shared content event or a session-specific lifecycle.
    /// A missing name means this Responses event has no implemented Sessions equivalent.
    #[must_use]
    pub fn session_name(self) -> Option<&'static str> {
        match self {
            Self::Error => Some("error"),
            Self::SessionCreated => Some("agent.session.created"),
            Self::SessionSubagentCreated => Some("agent.session.subagent.created"),
            Self::SessionInProgress => Some("agent.session.in_progress"),
            Self::SessionIdle => Some("agent.session.idle"),
            Self::SessionRequiresAction => Some("agent.session.requires_action"),
            Self::SessionTurnCreated => Some("agent.session.turn.created"),
            Self::SessionTurnInProgress => Some("agent.session.turn.in_progress"),
            Self::SessionTurnCompleted => Some("agent.session.turn.completed"),
            Self::SessionTurnFailed => Some("agent.session.turn.failed"),
            Self::SessionTurnCancelled => Some("agent.session.turn.cancelled"),
            Self::SessionItemAdded => Some("agent.session.turn.item.added"),
            Self::SessionItemDone => Some("agent.session.turn.item.done"),
            Self::OutputTextDelta => Some("agent.session.turn.output_text.delta"),
            Self::OutputTextDone => Some("agent.session.turn.output_text.done"),
            Self::ContentPartAdded => Some("agent.session.turn.content_part.added"),
            Self::ContentPartDone => Some("agent.session.turn.content_part.done"),
            Self::ReasoningSummaryPartAdded => Some("agent.session.turn.reasoning_summary_part.added"),
            Self::ReasoningSummaryPartDone => Some("agent.session.turn.reasoning_summary_part.done"),
            Self::ReasoningSummaryTextDelta => Some("agent.session.turn.reasoning_summary_text.delta"),
            Self::ReasoningSummaryTextDone => Some("agent.session.turn.reasoning_summary_text.done"),
            _ => None,
        }
    }
}

impl SessionEventData {
    #[must_use]
    pub fn sse_event_type(&self) -> SSEEventType {
        match self {
            Self::Error { .. } => SSEEventType::Error,
            Self::Created { .. } => SSEEventType::SessionCreated,
            Self::SubagentCreated { .. } => SSEEventType::SessionSubagentCreated,
            Self::InProgress { .. } => SSEEventType::SessionInProgress,
            Self::Idle { .. } => SSEEventType::SessionIdle,
            Self::RequiresAction { .. } => SSEEventType::SessionRequiresAction,
            Self::TurnCreated { .. } => SSEEventType::SessionTurnCreated,
            Self::TurnInProgress { .. } => SSEEventType::SessionTurnInProgress,
            Self::TurnCompleted { .. } => SSEEventType::SessionTurnCompleted,
            Self::TurnFailed { .. } => SSEEventType::SessionTurnFailed,
            Self::TurnCancelled { .. } => SSEEventType::SessionTurnCancelled,
            Self::ItemAdded { .. } => SSEEventType::SessionItemAdded,
            Self::ItemDone { .. } => SSEEventType::SessionItemDone,
            Self::ContentAdded { .. } => SSEEventType::ContentPartAdded,
            Self::ContentDone { .. } => SSEEventType::ContentPartDone,
            Self::SummaryDelta { .. } => SSEEventType::ReasoningSummaryTextDelta,
            Self::SummaryDone { .. } => SSEEventType::ReasoningSummaryTextDone,
            Self::SummaryPartAdded { .. } => SSEEventType::ReasoningSummaryPartAdded,
            Self::SummaryPartDone { .. } => SSEEventType::ReasoningSummaryPartDone,
            Self::TextDelta { .. } => SSEEventType::OutputTextDelta,
            Self::TextDone { .. } => SSEEventType::OutputTextDone,
        }
    }

    /// The declared wire name of this typed session event.
    ///
    /// # Panics
    /// Only if a new variant is added without its name in the shared event registry.
    #[must_use]
    pub fn event_type(&self) -> &'static str {
        // All variants above have a session wire name in this registry.
        self.sse_event_type()
            .session_name()
            .expect("declared session event name")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{EventPayload, normalize_sse_line, validate_frame};
    use serde_json::Value;

    #[test]
    fn responses_and_sessions_share_text_payload_normalization() {
        for namespace in ["response", "agent.session.turn"] {
            let line = format!(
                r#"data: {{"type":"{namespace}.output_text.delta","session_id":"sess_1","turn_id":"turn_1","item_id":"msg_1","output_index":2,"content_index":0,"delta":"hello"}}"#
            );
            let frame = normalize_sse_line(&line).unwrap();
            assert_eq!(frame.event_type, SSEEventType::OutputTextDelta);
            assert!(
                matches!(frame.payload, EventPayload::TextDelta { ref delta, output_index: Some(2), .. } if delta == "hello")
            );
            validate_frame(&frame).unwrap();
        }
    }

    #[test]
    fn recorded_session_streams_use_shared_registry_and_typed_envelopes() {
        let captures = [
            include_str!("../../../tests/cassettes/agent_sessions/sessions-streaming-openai.yaml"),
            include_str!("../../../tests/cassettes/agent_sessions/sessions-tools-openai.yaml"),
        ];
        let mut count = 0;
        for capture in captures {
            let capture: Value = serde_yaml::from_str(capture).unwrap();
            for turn in capture["turns"].as_array().unwrap() {
                let Some(lines) = turn["response"]["sse"].as_array() else {
                    continue;
                };
                for line in lines
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|line| line.starts_with("data:"))
                {
                    let frame = normalize_sse_line(line).expect("recorded session frame normalizes");
                    assert_ne!(frame.event_type, SSEEventType::Other, "{line}");
                    assert_eq!(frame.event_type.session_name(), frame.wire.event_type.as_deref());
                    if let EventPayload::Session(event) = &frame.payload {
                        assert_eq!(event.sse_event_type(), frame.event_type);
                        assert_eq!(event.event_type(), frame.wire.event_type.as_deref().unwrap());
                    }
                    validate_frame(&frame).unwrap();
                    count += 1;
                }
            }
        }
        assert!(count > 100);
    }

    #[test]
    fn session_input_items_allow_null_output_index_but_output_events_reject_invalid_indexes() {
        let input = r#"data: {"type":"agent.session.turn.item.added","event_id":"evt_1","session_id":"sess_1","turn_id":"turn_1","output_index":null,"item":{"type":"message","id":"msg_1","turn_id":"turn_1","role":"user","content":[{"type":"input_text","text":"hello"}],"status":"completed","phase":null}}"#;
        let frame = normalize_sse_line(input).unwrap();
        assert!(matches!(frame.payload, EventPayload::Session(_)));
        validate_frame(&frame).unwrap();
        for index in ["-1", "4294967296", "\"0\""] {
            assert!(
                normalize_sse_line(&input.replace("\"output_index\":null", &format!("\"output_index\":{index}")))
                    .is_none()
            );
        }
        let invalid = normalize_sse_line(r#"data: {"type":"agent.session.created","session":{}}"#).unwrap();
        assert!(validate_frame(&invalid).is_err());
    }
}
