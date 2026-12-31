use serde::de::Error as _;
use serde_json::{Map, Value};

use super::types::{EventFrame, EventPayload, SSEEventType, SSEItemType, ShellCommandUpdate, WireEvent};
use super::{ClassifiedSseLine, SseLine};
use crate::types::io::{AgentMessageContent, OutputItem};
use crate::types::request_response::ResponseSampling;
use crate::utils::common::{deserialize_from_str_opt, deserialize_from_value_opt, serialize_to_value};

impl TryFrom<WireEvent> for EventFrame {
    type Error = serde_json::Error;

    fn try_from(wire: WireEvent) -> Result<Self, Self::Error> {
        normalize_sse_value(serialize_to_value(&wire)?)
            .map_err(serde_json::Error::custom)?
            .ok_or_else(|| serde_json::Error::custom("invalid event envelope"))
    }
}

/// Normalize a raw SSE data line into a typed [`EventFrame`].
///
/// Expects an SSE `data:` field, with or without the optional space after the
/// colon.
/// Returns `None` for non-data lines, empty lines, and the `data: [DONE]`
/// sentinel.
#[must_use]
pub fn normalize_sse_line(line: &str) -> Option<EventFrame> {
    let ClassifiedSseLine::Data(data) = SseLine::parse(line) else {
        return None;
    };
    normalize_sse_data_checked(&data).ok().flatten()
}

#[derive(Debug, thiserror::Error)]
#[error("upstream stream has an invalid 'output_index': expected an unsigned 32-bit integer")]
pub(crate) struct InvalidOutputIndex;

/// Shares normalization with the public adapter while preserving invalid-index
/// errors for ingestion. Malformed frames remain a policy decision downstream.
pub(crate) fn normalize_sse_data_checked(data: &SseLine) -> Result<Option<EventFrame>, InvalidOutputIndex> {
    let Some(json) = deserialize_from_str_opt::<Value>(data.as_str()) else {
        return Ok(None);
    };
    normalize_sse_value(json)
}

/// Normalizes an already parsed SSE payload.
fn normalize_sse_value(mut json: Value) -> Result<Option<EventFrame>, InvalidOutputIndex> {
    let session_event = json
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|name| name.starts_with("agent.session."));
    if let Some(index) = json
        .get("output_index")
        .filter(|index| !(session_event && index.is_null()))
    {
        index
            .as_u64()
            .and_then(|index| u32::try_from(index).ok())
            .ok_or(InvalidOutputIndex)?;
    }
    let mut event_type = json
        .get("type")
        .and_then(Value::as_str)
        .map_or(SSEEventType::Other, SSEEventType::from);

    // vLLM can emit a completion event even when its response ran out of tokens.
    // Reconcile the explicit status before validation, accumulation, and delivery
    // so all consumers retain the same incomplete outcome and terminal details.
    if event_type == SSEEventType::ResponseCompleted && json["response"]["status"] == "incomplete" {
        event_type = SSEEventType::ResponseIncomplete;
        json["type"] = Value::String("response.incomplete".to_owned());
    }

    let payload = extract_payload(event_type, &json);
    let Some(wire) = deserialize_from_value_opt::<WireEvent>(json) else {
        return Ok(None);
    };
    Ok(Some(EventFrame {
        event_type,
        payload,
        wire,
    }))
}

/// Extract a typed payload from the JSON body based on the classified event type.
fn extract_payload(event_type: SSEEventType, json: &Value) -> EventPayload {
    match event_type {
        SSEEventType::Error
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
        | SSEEventType::SessionItemDone => deserialize_from_value_opt(json.clone()).map_or_else(
            || EventPayload::Raw(json.clone()),
            |event| EventPayload::Session(Box::new(event)),
        ),

        SSEEventType::ResponseCreated
        | SSEEventType::ResponseInProgress
        | SSEEventType::ResponseCompleted
        | SSEEventType::ResponseFailed
        | SSEEventType::ResponseIncomplete => extract_response_payload(json),

        SSEEventType::Keepalive
        | SSEEventType::ResponseSteerAccepted
        | SSEEventType::ResponseSteerPending
        | SSEEventType::ResponseSteerFailed => EventPayload::None,

        SSEEventType::OutputItemAdded => extract_output_item_added(json),
        SSEEventType::OutputItemDone => extract_output_item_done(json),

        SSEEventType::OutputTextDelta => extract_text_delta(json),
        SSEEventType::OutputTextDone => extract_text_done(json),

        SSEEventType::FunctionCallArgumentsDelta => extract_fn_call_args_delta(json),
        SSEEventType::FunctionCallArgumentsDone => extract_fn_call_args_done(json),
        SSEEventType::CustomToolCallInputDelta => extract_custom_tool_call_input_delta(json),
        SSEEventType::CustomToolCallInputDone => extract_custom_tool_call_input_done(json),
        SSEEventType::ShellCallCommandAdded => extract_shell_call_command_added(json),
        SSEEventType::ShellCallCommandDelta => extract_shell_call_command_delta(json),
        SSEEventType::ShellCallCommandDone => extract_shell_call_command_done(json),

        SSEEventType::ReasoningTextDelta => extract_reasoning_text_delta(json),
        SSEEventType::ReasoningTextDone => extract_reasoning_text_done(json),
        SSEEventType::ReasoningSummaryTextDelta => extract_reasoning_summary_text_delta(json),
        SSEEventType::ReasoningSummaryTextDone => extract_reasoning_summary_text_done(json),

        SSEEventType::ContentPartDone => extract_content_part_done(json),

        SSEEventType::ContentPartAdded
        | SSEEventType::ReasoningSummaryPartAdded
        | SSEEventType::ReasoningSummaryPartDone
        | SSEEventType::ReasoningPartAdded
        | SSEEventType::ReasoningPartDone
        | SSEEventType::FileSearchCallInProgress
        | SSEEventType::FileSearchCallSearching
        | SSEEventType::FileSearchCallCompleted
        | SSEEventType::WebSearchCallInProgress
        | SSEEventType::WebSearchCallSearching
        | SSEEventType::WebSearchCallCompleted
        | SSEEventType::CodeInterpreterCallInProgress
        | SSEEventType::CodeInterpreterCallCodeDelta
        | SSEEventType::CodeInterpreterCallCodeDone
        | SSEEventType::CodeInterpreterCallInterpreting
        | SSEEventType::CodeInterpreterCallCompleted
        | SSEEventType::McpCallInProgress
        | SSEEventType::McpCallArgumentsDelta
        | SSEEventType::McpCallArgumentsDone
        | SSEEventType::McpCallCompleted
        | SSEEventType::McpCallFailed
        | SSEEventType::McpListToolsInProgress
        | SSEEventType::McpListToolsCompleted
        | SSEEventType::McpListToolsFailed
        | SSEEventType::Other => EventPayload::Raw(json.clone()),
    }
}

fn json_str(json: &Value, key: &str) -> String {
    json[key].as_str().unwrap_or_default().to_string()
}

fn json_str_opt(json: &Value, key: &str) -> Option<String> {
    json[key].as_str().map(ToString::to_string)
}

/// An upstream output item's identifier: its non-empty `id`, else its non-empty `item_id`.
pub(crate) fn output_item_id(item: &Map<String, Value>) -> Option<&str> {
    let non_empty = |field| item.get(field).and_then(Value::as_str).filter(|id| !id.is_empty());
    non_empty("id").or_else(|| non_empty("item_id"))
}

fn item_id_or_empty(item: &Value) -> String {
    item.as_object().and_then(output_item_id).unwrap_or_default().to_owned()
}

fn json_output_index(json: &Value) -> Option<u32> {
    json.get("output_index")
        .and_then(Value::as_u64)
        .and_then(|index| u32::try_from(index).ok())
}

fn json_u32(json: &Value, key: &str) -> u32 {
    u32::try_from(json[key].as_u64().unwrap_or(0)).unwrap_or(u32::MAX)
}

fn extract_response_payload(json: &Value) -> EventPayload {
    let response = &json["response"];
    EventPayload::Response {
        id: json_str(response, "id"),
        status: json_str(response, "status"),
        usage: response
            .get("usage")
            .filter(|v| !v.is_null())
            .and_then(|v| deserialize_from_value_opt(v.clone())),
        service_tier: json_str_opt(response, "service_tier"),
        sampling: response_sampling(response),
    }
}

/// The sampling values an upstream response object reports. A malformed value reads as not reported.
pub(crate) fn response_sampling(response: &Value) -> ResponseSampling {
    ResponseSampling {
        top_p: response["top_p"].as_f64(),
        presence_penalty: response["presence_penalty"].as_f64(),
        frequency_penalty: response["frequency_penalty"].as_f64(),
        top_logprobs: response["top_logprobs"].as_i64(),
        temperature: response["temperature"].as_f64(),
    }
}

fn extract_output_item_added(json: &Value) -> EventPayload {
    let item = &json["item"];
    EventPayload::OutputItemAdded {
        item_id: item_id_or_empty(item),
        item_type: SSEItemType::from(json_str(item, "type")),
        output_index: json_output_index(json),
        name: json_str_opt(item, "name"),
        namespace: json_str_opt(item, "namespace"),
        call_id: json_str_opt(item, "call_id"),
        initial_item: if matches!(
            item["type"].as_str(),
            Some(
                "message"
                    | "function_call"
                    | "shell_call"
                    | "computer_call"
                    | "multi_agent_call"
                    | "multi_agent_call_output"
                    | "agent_message"
            )
        ) {
            deserialize_from_value_opt::<OutputItem>(item.clone()).map(Box::new)
        } else {
            None
        },
    }
}

fn extract_output_item_done(json: &Value) -> EventPayload {
    let mut item = json["item"].clone();
    let item_id = item_id_or_empty(&item);
    if !item_id.is_empty()
        && item["id"].as_str().is_none_or(str::is_empty)
        && let Some(item) = item.as_object_mut()
    {
        item.insert("id".to_owned(), Value::String(item_id.clone()));
    }
    EventPayload::OutputItemDone {
        item_id,
        item_type: SSEItemType::from(json_str(&item, "type")),
        output_index: json_output_index(json),
        item,
    }
}

fn extract_content_part_done(json: &Value) -> EventPayload {
    let Some(content_index) = json["content_index"]
        .as_u64()
        .and_then(|index| u32::try_from(index).ok())
    else {
        return EventPayload::Raw(json.clone());
    };
    if let Some(part) = deserialize_from_value_opt::<AgentMessageContent>(json["part"].clone()) {
        return EventPayload::ContentPartDone {
            item_id: json_str(json, "item_id"),
            output_index: json_output_index(json),
            content_index,
            part,
        };
    }
    EventPayload::Raw(json.clone())
}

fn extract_text_delta(json: &Value) -> EventPayload {
    EventPayload::TextDelta {
        delta: json_str(json, "delta"),
        item_id: json_str(json, "item_id"),
        output_index: json_output_index(json),
        content_index: json_u32(json, "content_index"),
    }
}

// Note: If upstream omits `content_index`, `json_u32` defaults to index 0,
// matching the standard single-part message contract.
fn extract_text_done(json: &Value) -> EventPayload {
    EventPayload::TextDone {
        text: json_str(json, "text"),
        item_id: json_str(json, "item_id"),
        output_index: json_output_index(json),
        content_index: json_u32(json, "content_index"),
    }
}

fn extract_shell_call_command_added(json: &Value) -> EventPayload {
    extract_shell_command(json, ShellCommandUpdate::Added(json_str(json, "command")))
}

fn extract_shell_call_command_delta(json: &Value) -> EventPayload {
    extract_shell_command(json, ShellCommandUpdate::Delta(json_str(json, "delta")))
}

fn extract_shell_call_command_done(json: &Value) -> EventPayload {
    extract_shell_command(json, ShellCommandUpdate::Done(json_str(json, "command")))
}

fn extract_shell_command(json: &Value, update: ShellCommandUpdate) -> EventPayload {
    EventPayload::ShellCallCommand {
        item_id: json_str(json, "item_id"),
        output_index: json_output_index(json).unwrap_or_default(),
        command_index: json_u32(json, "command_index"),
        update,
    }
}

fn extract_fn_call_args_delta(json: &Value) -> EventPayload {
    EventPayload::FunctionCallArgsDelta {
        delta: json_str(json, "delta"),
        call_id: json_str_opt(json, "call_id"),
        item_id: json_str(json, "item_id"),
        output_index: json_output_index(json),
    }
}

fn extract_fn_call_args_done(json: &Value) -> EventPayload {
    EventPayload::FunctionCallArgsDone {
        arguments: json_str(json, "arguments"),
        call_id: json_str_opt(json, "call_id"),
        item_id: json_str(json, "item_id"),
        name: json_str(json, "name"),
        output_index: json_output_index(json),
    }
}

fn extract_custom_tool_call_input_delta(json: &Value) -> EventPayload {
    EventPayload::CustomToolCallInputDelta {
        delta: json_str(json, "delta"),
        item_id: json_str(json, "item_id"),
        output_index: json_output_index(json),
    }
}

fn extract_custom_tool_call_input_done(json: &Value) -> EventPayload {
    EventPayload::CustomToolCallInputDone {
        input: json_str(json, "input"),
        item_id: json_str(json, "item_id"),
        output_index: json_output_index(json),
    }
}

fn extract_reasoning_text_delta(json: &Value) -> EventPayload {
    EventPayload::ReasoningTextDelta {
        delta: json_str(json, "delta"),
        item_id: json_str(json, "item_id"),
        output_index: json_output_index(json),
        content_index: json_u32(json, "content_index"),
    }
}

fn extract_reasoning_text_done(json: &Value) -> EventPayload {
    EventPayload::ReasoningTextDone {
        text: json_str(json, "text"),
        item_id: json_str(json, "item_id"),
        output_index: json_output_index(json),
        content_index: json_u32(json, "content_index"),
    }
}

fn extract_reasoning_summary_text_delta(json: &Value) -> EventPayload {
    EventPayload::ReasoningSummaryTextDelta {
        delta: json_str(json, "delta"),
        item_id: json_str(json, "item_id"),
        output_index: json_output_index(json),
        summary_index: json_u32(json, "summary_index"),
    }
}

fn extract_reasoning_summary_text_done(json: &Value) -> EventPayload {
    EventPayload::ReasoningSummaryTextDone {
        text: json_str(json, "text"),
        item_id: json_str(json, "item_id"),
        output_index: json_output_index(json),
        summary_index: json_u32(json, "summary_index"),
    }
}
