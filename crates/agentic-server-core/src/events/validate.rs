use serde::Deserialize;
use serde_json::{Map, Value};
use thiserror::Error;

use super::normalize::output_item_id;
use super::{EventFrame, EventPayload, SSEEventType, SSEItemType};
use crate::types::io::OutputItem;
use crate::types::request_response::ResponseSampling;

#[derive(Debug, Error)]
#[error("{0}")]
pub(crate) struct EventError(String);

#[derive(Debug)]
pub(crate) struct ValidatedFrame<'a> {
    pub(crate) item: Option<ValidatedItem<'a>>,
}

#[derive(Debug)]
pub(crate) struct ValidatedItem<'a> {
    pub(crate) item_id: &'a str,
    pub(crate) output_index: u32,
    /// None for shared content events whose owner is resolved by the accumulator.
    pub(crate) item_type: Option<SSEItemType>,
    pub(crate) done_item: Option<OutputItem>,
}

/// Validates the stateless wire-format requirements of one normalized frame.
pub(crate) fn validate_frame(frame: &EventFrame) -> Result<ValidatedFrame<'_>, EventError> {
    let event_name = frame
        .wire
        .event_type
        .as_deref()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| invalid("streaming event has no valid 'type'"))?;

    match frame.event_type {
        SSEEventType::ResponseCreated
        | SSEEventType::ResponseInProgress
        | SSEEventType::ResponseCompleted
        | SSEEventType::ResponseFailed
        | SSEEventType::ResponseIncomplete => {
            validate_response_event(frame, event_name)?;
            Ok(ValidatedFrame { item: None })
        }
        SSEEventType::OutputItemAdded => {
            validate_output_item(frame, event_name, false).map(|item| ValidatedFrame { item: Some(item) })
        }
        SSEEventType::OutputItemDone => {
            validate_output_item(frame, event_name, true).map(|item| ValidatedFrame { item: Some(item) })
        }
        SSEEventType::SessionCreated
        | SSEEventType::SessionSubagentCreated
        | SSEEventType::SessionInProgress
        | SSEEventType::SessionIdle
        | SSEEventType::SessionRequiresAction
        | SSEEventType::SessionTurnCreated
        | SSEEventType::SessionTurnInProgress
        | SSEEventType::SessionTurnCompleted
        | SSEEventType::SessionTurnFailed
        | SSEEventType::SessionTurnCancelled
        | SSEEventType::SessionItemAdded
        | SSEEventType::SessionItemDone => {
            if !matches!(frame.payload, EventPayload::Session(_)) {
                return Err(invalid("invalid session event envelope"));
            }
            Ok(ValidatedFrame { item: None })
        }
        SSEEventType::Error
        | SSEEventType::Keepalive
        | SSEEventType::ResponseSteerAccepted
        | SSEEventType::ResponseSteerPending
        | SSEEventType::ResponseSteerFailed
        | SSEEventType::Other => Ok(ValidatedFrame { item: None }),
        event_type => {
            let output_index = required_output_index(frame, event_name)?;
            let item_id = validate_event_item_id(frame, event_name)?;
            validate_event_fields(&frame.wire.rest, event_type, event_name)?;
            if event_type == SSEEventType::ContentPartDone
                && !matches!(frame.payload, EventPayload::ContentPartDone { .. })
            {
                return Err(invalid("invalid completed content part"));
            }
            let item_type = expected_item_type(frame);
            if item_type.is_none()
                && !matches!(
                    event_type,
                    SSEEventType::ContentPartAdded | SSEEventType::ContentPartDone
                )
            {
                return Err(invalid(format!(
                    "upstream output item type for event '{event_name}' is unsupported"
                )));
            }
            Ok(ValidatedFrame {
                item: Some(ValidatedItem {
                    item_id,
                    output_index,
                    item_type,
                    done_item: None,
                }),
            })
        }
    }
}

pub(crate) fn expected_item_type(frame: &EventFrame) -> Option<SSEItemType> {
    match frame.event_type {
        SSEEventType::OutputTextDelta | SSEEventType::OutputTextDone => Some(SSEItemType::Message),
        SSEEventType::FunctionCallArgumentsDelta | SSEEventType::FunctionCallArgumentsDone => {
            Some(SSEItemType::FunctionCall)
        }
        SSEEventType::CustomToolCallInputDelta | SSEEventType::CustomToolCallInputDone => {
            Some(SSEItemType::CustomToolCall)
        }
        SSEEventType::ShellCallCommandAdded
        | SSEEventType::ShellCallCommandDelta
        | SSEEventType::ShellCallCommandDone => Some(SSEItemType::ShellCall),
        SSEEventType::ReasoningTextDelta
        | SSEEventType::ReasoningTextDone
        | SSEEventType::ReasoningPartAdded
        | SSEEventType::ReasoningPartDone
        | SSEEventType::ReasoningSummaryTextDelta
        | SSEEventType::ReasoningSummaryTextDone
        | SSEEventType::ReasoningSummaryPartAdded
        | SSEEventType::ReasoningSummaryPartDone => Some(SSEItemType::Reasoning),
        SSEEventType::FileSearchCallInProgress
        | SSEEventType::FileSearchCallSearching
        | SSEEventType::FileSearchCallCompleted => Some(SSEItemType::FileSearchCall),
        SSEEventType::WebSearchCallInProgress
        | SSEEventType::WebSearchCallSearching
        | SSEEventType::WebSearchCallCompleted => Some(SSEItemType::WebSearchCall),
        SSEEventType::CodeInterpreterCallInProgress
        | SSEEventType::CodeInterpreterCallCodeDelta
        | SSEEventType::CodeInterpreterCallCodeDone
        | SSEEventType::CodeInterpreterCallInterpreting
        | SSEEventType::CodeInterpreterCallCompleted => Some(SSEItemType::CodeInterpreterCall),
        SSEEventType::McpCallInProgress
        | SSEEventType::McpCallArgumentsDelta
        | SSEEventType::McpCallArgumentsDone
        | SSEEventType::McpCallCompleted
        | SSEEventType::McpCallFailed => Some(SSEItemType::McpCall),
        SSEEventType::McpListToolsInProgress
        | SSEEventType::McpListToolsCompleted
        | SSEEventType::McpListToolsFailed => Some(SSEItemType::McpListTools),
        SSEEventType::ContentPartAdded
        | SSEEventType::ContentPartDone
        | SSEEventType::ResponseCreated
        | SSEEventType::ResponseInProgress
        | SSEEventType::ResponseCompleted
        | SSEEventType::ResponseFailed
        | SSEEventType::ResponseIncomplete
        | SSEEventType::ResponseSteerAccepted
        | SSEEventType::ResponseSteerPending
        | SSEEventType::ResponseSteerFailed
        | SSEEventType::OutputItemAdded
        | SSEEventType::OutputItemDone
        | SSEEventType::Error
        | SSEEventType::Keepalive
        | SSEEventType::SessionCreated
        | SSEEventType::SessionSubagentCreated
        | SSEEventType::SessionInProgress
        | SSEEventType::SessionIdle
        | SSEEventType::SessionRequiresAction
        | SSEEventType::SessionTurnCreated
        | SSEEventType::SessionTurnInProgress
        | SSEEventType::SessionTurnCompleted
        | SSEEventType::SessionTurnFailed
        | SSEEventType::SessionTurnCancelled
        | SSEEventType::SessionItemAdded
        | SSEEventType::SessionItemDone
        | SSEEventType::Other => None,
    }
}

pub(crate) fn output_item_identity<'a>(
    item: &'a Map<String, Value>,
    owner: &str,
) -> Result<(&'a str, SSEItemType), EventError> {
    let item_id = output_item_id(item).ok_or_else(|| missing_field(owner, "id"))?;
    let item_type_name = required_str(item, "type", owner)?;
    let item_type = item_type_name
        .parse()
        .map_err(|()| invalid(format!("upstream output item type '{item_type_name}' is unsupported")))?;
    Ok((item_id, item_type))
}

/// The status of an upstream response object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UpstreamStatus {
    InProgress,
    Completed,
    Failed,
    Incomplete,
}

/// What strict ingestion requires of an upstream response object, in a complete body or a `response.*` event.
#[derive(Debug, Deserialize)]
pub(crate) struct UpstreamResponse {
    /// Missing reads as empty, which [`UpstreamResponse::decode`] rejects with the field's name.
    #[serde(default)]
    id: String,
    pub(crate) status: UpstreamStatus,
    /// Decoded only so that a `service_tier` that is not a string or null is rejected.
    #[serde(default, rename = "service_tier")]
    _service_tier: Option<String>,
    #[serde(flatten)]
    pub(crate) sampling: ResponseSampling,
}

impl UpstreamResponse {
    /// Decodes the response object; `id` must be non-empty.
    pub(crate) fn decode(response: &Value) -> Result<Self, EventError> {
        let decoded =
            Self::deserialize(response).map_err(|error| invalid(format!("upstream response is invalid: {error}")))?;
        if decoded.id.is_empty() {
            return Err(missing_field("upstream response", "id"));
        }
        Ok(decoded)
    }
}

fn validate_response_event(frame: &EventFrame, event_name: &str) -> Result<(), EventError> {
    let response = frame
        .wire
        .rest
        .get("response")
        .filter(|response| response.is_object())
        .ok_or_else(|| missing_field(event_name, "response"))?;
    let status = UpstreamResponse::decode(response)?.status;
    let expected = match frame.event_type {
        SSEEventType::ResponseCreated | SSEEventType::ResponseInProgress => UpstreamStatus::InProgress,
        SSEEventType::ResponseCompleted => UpstreamStatus::Completed,
        SSEEventType::ResponseFailed => UpstreamStatus::Failed,
        SSEEventType::ResponseIncomplete => UpstreamStatus::Incomplete,
        _ => return Ok(()),
    };
    if status == expected {
        return Ok(());
    }
    Err(invalid(format!(
        "upstream stream event '{event_name}' has status {status:?}, expected {expected:?}"
    )))
}

fn validate_output_item<'a>(
    frame: &'a EventFrame,
    event_name: &str,
    complete: bool,
) -> Result<ValidatedItem<'a>, EventError> {
    let output_index = required_output_index(frame, event_name)?;
    let item = required_object(&frame.wire.rest, "item", event_name)?;
    let (item_id, item_type) = output_item_identity(item, "output item")?;
    if !complete {
        if item_type.is_collaboration()
            && !matches!(
                &frame.payload,
                EventPayload::OutputItemAdded {
                    initial_item: Some(_),
                    ..
                }
            )
        {
            return Err(invalid("collaboration item has an invalid opening snapshot"));
        }
        return Ok(ValidatedItem {
            item_id,
            output_index,
            item_type: Some(item_type),
            done_item: None,
        });
    }

    let mut canonical = Value::Object(item.clone());
    if canonical.get("id").and_then(Value::as_str).is_none_or(str::is_empty) {
        canonical["id"] = Value::String(item_id.to_owned());
    }
    let output = OutputItem::deserialize(canonical)
        .map_err(|error| invalid(format!("upstream stream output item is invalid: {error}")))?;
    if SSEItemType::try_from(&output) != Ok(item_type) {
        return Err(invalid(format!(
            "upstream output item type '{}' is unsupported",
            item_type.as_str()
        )));
    }
    Ok(ValidatedItem {
        item_id,
        output_index,
        item_type: Some(item_type),
        done_item: Some(output),
    })
}

fn validate_event_item_id<'a>(frame: &'a EventFrame, event_name: &str) -> Result<&'a str, EventError> {
    if matches!(
        frame.event_type,
        SSEEventType::ShellCallCommandAdded | SSEEventType::ShellCallCommandDelta | SSEEventType::ShellCallCommandDone
    ) && !frame.wire.rest.contains_key("item_id")
    {
        // Only native shell command events may omit the ID and resolve by output_index.
        return Ok("");
    }
    let item_id = required_str(&frame.wire.rest, "item_id", event_name)?;
    Ok(item_id)
}

fn validate_event_fields(
    event: &Map<String, Value>,
    event_type: SSEEventType,
    event_name: &str,
) -> Result<(), EventError> {
    match event_type {
        SSEEventType::ShellCallCommandAdded
        | SSEEventType::ShellCallCommandDelta
        | SSEEventType::ShellCallCommandDone => {
            required_u32(event, "command_index", event_name)?;
        }
        SSEEventType::OutputTextDelta
        | SSEEventType::OutputTextDone
        | SSEEventType::ContentPartAdded
        | SSEEventType::ContentPartDone
        | SSEEventType::ReasoningTextDelta
        | SSEEventType::ReasoningTextDone
        | SSEEventType::ReasoningPartAdded
        | SSEEventType::ReasoningPartDone => {
            required_u32(event, "content_index", event_name)?;
        }
        SSEEventType::ReasoningSummaryTextDelta
        | SSEEventType::ReasoningSummaryTextDone
        | SSEEventType::ReasoningSummaryPartAdded
        | SSEEventType::ReasoningSummaryPartDone => {
            required_u32(event, "summary_index", event_name)?;
        }
        _ => {}
    }

    let required = match event_type {
        SSEEventType::OutputTextDelta
        | SSEEventType::FunctionCallArgumentsDelta
        | SSEEventType::CustomToolCallInputDelta
        | SSEEventType::ShellCallCommandDelta
        | SSEEventType::ReasoningTextDelta
        | SSEEventType::ReasoningSummaryTextDelta
        | SSEEventType::McpCallArgumentsDelta
        | SSEEventType::CodeInterpreterCallCodeDelta => Some("delta"),
        SSEEventType::OutputTextDone | SSEEventType::ReasoningTextDone | SSEEventType::ReasoningSummaryTextDone => {
            Some("text")
        }
        SSEEventType::FunctionCallArgumentsDone | SSEEventType::McpCallArgumentsDone => Some("arguments"),
        SSEEventType::CodeInterpreterCallCodeDone => Some("code"),
        SSEEventType::CustomToolCallInputDone => Some("input"),
        SSEEventType::ShellCallCommandAdded | SSEEventType::ShellCallCommandDone => Some("command"),
        SSEEventType::ReasoningSummaryPartAdded
        | SSEEventType::ReasoningSummaryPartDone
        | SSEEventType::ContentPartAdded
        | SSEEventType::ContentPartDone
        | SSEEventType::ReasoningPartAdded
        | SSEEventType::ReasoningPartDone => {
            required_object(event, "part", event_name)?;
            None
        }
        SSEEventType::ResponseCreated
        | SSEEventType::ResponseInProgress
        | SSEEventType::ResponseCompleted
        | SSEEventType::ResponseFailed
        | SSEEventType::ResponseIncomplete
        | SSEEventType::ResponseSteerAccepted
        | SSEEventType::ResponseSteerPending
        | SSEEventType::ResponseSteerFailed
        | SSEEventType::OutputItemAdded
        | SSEEventType::OutputItemDone
        | SSEEventType::FileSearchCallInProgress
        | SSEEventType::FileSearchCallSearching
        | SSEEventType::FileSearchCallCompleted
        | SSEEventType::WebSearchCallInProgress
        | SSEEventType::WebSearchCallSearching
        | SSEEventType::WebSearchCallCompleted
        | SSEEventType::CodeInterpreterCallInProgress
        | SSEEventType::CodeInterpreterCallInterpreting
        | SSEEventType::CodeInterpreterCallCompleted
        | SSEEventType::McpCallInProgress
        | SSEEventType::McpCallCompleted
        | SSEEventType::McpCallFailed
        | SSEEventType::McpListToolsInProgress
        | SSEEventType::McpListToolsCompleted
        | SSEEventType::McpListToolsFailed
        | SSEEventType::Error
        | SSEEventType::Keepalive
        | SSEEventType::SessionCreated
        | SSEEventType::SessionSubagentCreated
        | SSEEventType::SessionInProgress
        | SSEEventType::SessionIdle
        | SSEEventType::SessionRequiresAction
        | SSEEventType::SessionTurnCreated
        | SSEEventType::SessionTurnInProgress
        | SSEEventType::SessionTurnCompleted
        | SSEEventType::SessionTurnFailed
        | SSEEventType::SessionTurnCancelled
        | SSEEventType::SessionItemAdded
        | SSEEventType::SessionItemDone
        | SSEEventType::Other => None,
    };
    if let Some(field) = required {
        required_string(event, field, event_name)?;
    }
    Ok(())
}

fn required_output_index(frame: &EventFrame, owner: &str) -> Result<u32, EventError> {
    frame.output_index().ok_or_else(|| missing_field(owner, "output_index"))
}

fn required_str<'a>(value: &'a Map<String, Value>, field: &str, owner: &str) -> Result<&'a str, EventError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| missing_field(owner, field))
}

fn required_string<'a>(value: &'a Map<String, Value>, field: &str, owner: &str) -> Result<&'a str, EventError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| missing_field(owner, field))
}

fn required_object<'a>(
    value: &'a Map<String, Value>,
    field: &str,
    owner: &str,
) -> Result<&'a Map<String, Value>, EventError> {
    value
        .get(field)
        .and_then(Value::as_object)
        .ok_or_else(|| missing_field(owner, field))
}

fn required_u32(value: &Map<String, Value>, field: &str, owner: &str) -> Result<u32, EventError> {
    value
        .get(field)
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| missing_field(owner, field))
}

fn missing_field(owner: &str, field: &str) -> EventError {
    invalid(format!("{owner} has no valid '{field}'"))
}

fn invalid(message: impl Into<String>) -> EventError {
    EventError(message.into())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::validate_frame;
    use crate::events::{EventPayload, SSEEventType, normalize_sse_line};

    #[test]
    fn summary_parts_require_summary_indexes_and_structured_content() {
        for kind in [
            "response.reasoning_summary_part.added",
            "response.reasoning_summary_part.done",
        ] {
            let event = json!({"type":kind, "item_id":"rs_test", "output_index":0, "summary_index":0, "part":{"type":"summary_text", "text":"summary"}});
            let frame = normalize_sse_line(&format!("data: {event}")).unwrap();
            assert!(validate_frame(&frame).is_ok());
            for field in ["item_id", "output_index", "summary_index", "part"] {
                let mut malformed = event.clone();
                malformed.as_object_mut().unwrap().remove(field);
                let frame = normalize_sse_line(&format!("data: {malformed}")).unwrap();
                assert!(validate_frame(&frame).is_err(), "{kind} requires {field}");
            }
        }
    }

    #[test]
    fn steering_controls_have_no_output_item_lifecycle() {
        let descriptor = json!({"id": "steer_test", "previous_response_id": "resp_test"});
        for (event, expected_type) in [
            (
                json!({"type": "response.steer.accepted", "steer": descriptor}),
                SSEEventType::ResponseSteerAccepted,
            ),
            (
                json!({"type": "response.steer.pending", "steer": descriptor,
                "reason": "waiting_for_required_input",
                "required_input": [{"type": "function_call_output", "call_id": "call_test", "name": "get_weather"}]}),
                SSEEventType::ResponseSteerPending,
            ),
            (
                json!({"type": "response.steer.failed",
                "steer": {"id": "steer_test", "previous_response_id": "resp_test", "input": "Keep the revised scope."},
                "error": {"type": "invalid_request_error", "code": "successor_creation_failed", "message": "Failed."}}),
                SSEEventType::ResponseSteerFailed,
            ),
        ] {
            let frame = normalize_sse_line(&format!("data: {event}")).unwrap();
            assert_eq!(frame.event_type, expected_type);
            assert!(matches!(frame.payload, EventPayload::None));
            assert!(frame.wire.output_index.is_none());
            assert_eq!(frame.wire.rest["steer"], event["steer"]);
            assert!(validate_frame(&frame).unwrap().item.is_none());
            assert_eq!(super::expected_item_type(&frame), None);
        }
    }

    #[test]
    fn only_native_shell_command_events_allow_omitted_item_id() {
        for (event_type, allows_omitted_id) in [
            ("response.shell_call_command.added", true),
            ("response.shell_call_command.delta", true),
            ("response.shell_call_command.done", true),
            ("response.function_call_arguments.delta", false),
            ("response.function_call_arguments.done", false),
            ("response.custom_tool_call_input.delta", false),
            ("response.custom_tool_call_input.done", false),
            ("response.mcp_call_arguments.delta", false),
        ] {
            let event = json!({
                "type": event_type,
                "output_index": 0,
                "command_index": 0,
                "command": "pwd",
                "delta": "",
                "arguments": "{}",
                "input": "pwd"
            });
            let frame = normalize_sse_line(&format!("data: {event}")).unwrap();
            assert_eq!(validate_frame(&frame).is_ok(), allows_omitted_id, "{event_type}");

            for item_id in [json!(""), json!(null), json!(42), json!("sh_1")] {
                let mut event = event.clone();
                event["item_id"] = item_id.clone();
                let frame = normalize_sse_line(&format!("data: {event}")).unwrap();
                assert_eq!(
                    validate_frame(&frame).is_ok(),
                    item_id == json!("sh_1"),
                    "{event_type} with item_id={item_id}"
                );
            }
        }
    }
}
