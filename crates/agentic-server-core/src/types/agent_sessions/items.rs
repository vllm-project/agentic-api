//! Sessions add ownership and wire presentation to the shared canonical history item.

mod wire;

use serde::{Deserialize, ser::Error as SerError};
use serde_json::{Error as JsonError, Map, Value};
use std::collections::{HashMap, HashSet};

use super::RequiredAction;
use super::requests::SessionRequestError;
use crate::types::event::MessageStatus;
use crate::types::io::input::{FunctionToolResultMessage, InputMessageContent, ToolCallOutput, ToolOutputContent};
use crate::types::io::{InOutItem, InputContent, InputItem, InputMessage, InputTextContent, OutputItem};
use crate::utils::common::{deserialize_from_str, uuid7_str};
use wire::SessionItemWire;

#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "SessionItemWire")]
pub struct SessionItem {
    pub id: String,
    pub turn_id: String,
    pub data: InOutItem,
    /// Session tool failures are retained separately from the shared public item.
    pub failed: bool,
    pub tool_error: Option<String>,
}

impl SessionItem {
    /// Records a gateway tool failure on this call or its result.
    pub(crate) fn fail_with(&mut self, error: &str) {
        self.failed = true;
        self.tool_error = Some(error.to_owned());
    }

    /// The `function_call_output` a client tool result adds. A failed result carries its error, or a generic one.
    ///
    /// # Errors
    /// Returns an error for unsupported tool result content.
    pub(crate) fn from_tool_result(
        call_id: String,
        turn_id: String,
        output: Option<ToolCallOutput>,
        success: bool,
        error: Option<String>,
    ) -> Result<Self, SessionRequestError> {
        let error = (!success).then(|| error.unwrap_or_else(|| "Tool call failed.".into()));
        let output = match &error {
            None => tool_output(output)?,
            Some(error) => ToolCallOutput::Text(error.clone()),
        };
        let id = uuid7_str("fco_");
        Ok(Self {
            id: id.clone(),
            turn_id,
            data: InOutItem::Input(InputItem::FunctionCallOutput(FunctionToolResultMessage {
                id: Some(id),
                call_id,
                status: Some(MessageStatus::Completed),
                output,
            })),
            failed: !success,
            tool_error: error,
        })
    }

    /// # Errors
    /// Returns an error for unsupported message content.
    pub(crate) fn from_message(mut message: InputMessage, turn_id: &str) -> Result<Self, SessionRequestError> {
        if let InputMessageContent::Text(text) = &mut message.content {
            message.content = InputMessageContent::Parts(vec![InputContent::InputText(InputTextContent::new(
                std::mem::take(text),
            ))]);
        }
        if let InputMessageContent::Parts(parts) = &message.content {
            for part in parts {
                match part {
                    InputContent::InputText(_) => {}
                    InputContent::InputImage(image) if image.image_url.is_some() => {}
                    _ => {
                        return Err(SessionRequestError::invalid(
                            "This session input content is not supported.",
                            Some("input"),
                        ));
                    }
                }
            }
        }
        let id = message.id.get_or_insert_with(|| uuid7_str("msg_")).clone();
        message.status = Some(MessageStatus::Completed);
        Ok(Self {
            id,
            turn_id: turn_id.into(),
            data: InOutItem::Input(InputItem::Message(message)),
            failed: false,
            tool_error: None,
        })
    }

    /// # Errors
    /// Returns an error for output outside the supported Sessions item types.
    pub(crate) fn output_id(output: &OutputItem) -> Result<Option<String>, SessionRequestError> {
        let id = match output {
            OutputItem::Message(item) => item.id.clone(),
            OutputItem::FunctionCall(call) => execution_id(&call.call_id),
            OutputItem::WebSearchCall(call) => execution_id(&call.id),
            OutputItem::McpCall(call) => execution_id(&call.id),
            OutputItem::Reasoning(item) => item.id.clone(),
            OutputItem::AgentMessage(item) => item.id.clone(),
            OutputItem::CreateSubagentCall(item) => item.id.clone(),
            OutputItem::SendSubagentInputCall(item) => item.id.clone(),
            OutputItem::WaitForSubagentsCall(item) => item.id.clone(),
            OutputItem::InterruptSubagentCall(item) => item.id.clone(),

            // These items remain inference context, outside the Sessions public item union.
            OutputItem::McpListTools(_)
            | OutputItem::ToolSearchCall(_)
            | OutputItem::ToolSearchOutput(_)
            | OutputItem::Compaction(_) => {
                return Ok(None);
            }
            _ => {
                return Err(SessionRequestError::invalid(
                    "This output item is not supported by managed sessions.",
                    None,
                ));
            }
        };
        Ok(Some(id))
    }

    /// # Errors
    /// Returns an error for unsupported output or malformed tool arguments.
    pub(crate) fn from_output(output: OutputItem, turn_id: &str) -> Result<Option<Self>, SessionRequestError> {
        let Some(id) = Self::output_id(&output)? else {
            return Ok(None);
        };
        let mut data = InOutItem::Output(output);
        data.set_id(id.clone());
        let mut tool_error = None;
        if let InOutItem::Output(OutputItem::FunctionCall(call)) = &mut data {
            call.call_id.clone_from(&id);
            // A client cannot run a call without object arguments. The call fails here, and the model sees the error.
            if object_arguments(&call.arguments).is_none() {
                tool_error = Some("Function call arguments must be a JSON object.".to_owned());
            }
        }
        Ok(Some(Self {
            id,
            turn_id: turn_id.into(),
            data,
            failed: tool_error.is_some(),
            tool_error,
        }))
    }

    /// Restore the coordinator's call addresses after admitting public Sessions tool results.
    pub(crate) fn rebind_call_outputs(items: &mut [InOutItem], calls: &HashMap<String, &str>) {
        for item in items {
            if let InOutItem::Input(InputItem::FunctionCallOutput(output)) = item
                && let Some(call) = calls.get(output.call_id.as_str())
            {
                output.call_id = (*call).into();
            }
        }
    }

    /// The client action this item requires: a function call that has not failed.
    pub(crate) fn required_action(&self) -> Option<RequiredAction> {
        match &self.data {
            InOutItem::Output(OutputItem::FunctionCall(call)) if !self.failed => Some(RequiredAction::FunctionCall {
                call_id: call.call_id.clone(),
                turn_id: self.turn_id.clone(),
                name: call.name.clone(),
                arguments: object_arguments(&call.arguments).unwrap_or_default(),
            }),
            _ => None,
        }
    }

    /// Call IDs that have a function call output among `items`.
    pub(crate) fn answered_calls<'a>(items: impl IntoIterator<Item = &'a Self>) -> HashSet<String> {
        items
            .into_iter()
            .filter_map(|item| match &item.data {
                InOutItem::Input(InputItem::FunctionCallOutput(output)) => Some(output.call_id.clone()),
                _ => None,
            })
            .collect()
    }

    /// Whether this item is a function call with no output among `answered`.
    pub(crate) fn is_unanswered_call(&self, answered: &HashSet<String>) -> bool {
        matches!(&self.data, InOutItem::Output(OutputItem::FunctionCall(call)) if !answered.contains(&call.call_id))
    }

    /// Supply a cancelled or abandoned call's failure only in model-facing history.
    pub(crate) fn unanswered_failure(&self, answered: &HashSet<String>) -> Option<InputItem> {
        match &self.data {
            InOutItem::Output(OutputItem::FunctionCall(call)) if self.failed && !answered.contains(&call.call_id) => {
                Some(InputItem::FunctionCallOutput(FunctionToolResultMessage {
                    id: None,
                    status: None,
                    call_id: call.call_id.clone(),
                    output: self
                        .tool_error
                        .clone()
                        .unwrap_or_else(|| "Function call ended without a result.".into())
                        .into(),
                }))
            }
            _ => None,
        }
    }

    /// # Errors
    /// Returns an error for items that cannot be used as inference input.
    fn into_input(self) -> Result<InputItem, JsonError> {
        match self.data {
            InOutItem::Input(item) => Ok(item),
            InOutItem::Output(item) => item
                .to_input_item()
                .ok_or_else(|| <JsonError as SerError>::custom("item cannot be used as input")),
        }
    }

    /// # Errors
    /// Returns an error for unsupported stored content.
    pub(crate) fn from_canonical(item: InOutItem, turn_id: &str) -> Result<Option<Self>, SessionRequestError> {
        match item {
            InOutItem::Output(output) => Self::from_output(output, turn_id),
            InOutItem::Input(InputItem::Message(message)) => Self::from_message(message, turn_id).map(Some),
            InOutItem::Input(InputItem::FunctionCallOutput(mut result)) => {
                result.call_id = execution_id(&result.call_id);
                let id = result.id.get_or_insert_with(|| uuid7_str("fco_")).clone();
                Ok(Some(Self {
                    id,
                    turn_id: turn_id.into(),
                    data: InOutItem::Input(InputItem::FunctionCallOutput(result)),
                    failed: false,
                    tool_error: None,
                }))
            }
            InOutItem::Input(_) => Ok(None),
        }
    }
}

// These private serde adapters describe only the Sessions wire differences. The mode
// handler, storage, ingestion, and tools all use the shared InOutItem above.
/// Sessions present call arguments as an object. Other model text is presented empty: such a function call has
/// failed (see [`SessionItem::from_output`]), and such an MCP call carries its tool's error.
fn object_arguments(text: &str) -> Option<Map<String, Value>> {
    if text.is_empty() {
        Some(Map::new())
    } else {
        deserialize_from_str(text).ok()
    }
}

pub(crate) fn execution_id(id: &str) -> String {
    if id.starts_with("exec_") {
        id.to_owned()
    } else {
        format!("exec_{id}")
    }
}

fn tool_output(output: Option<ToolCallOutput>) -> Result<ToolCallOutput, SessionRequestError> {
    let output = output.unwrap_or_else(|| ToolCallOutput::Content(Vec::new()));
    if let ToolCallOutput::Content(parts) = &output {
        for part in parts {
            match part {
                ToolOutputContent::InputText(_) => {}
                ToolOutputContent::InputImage(image) if image.image_url.is_some() => {}
                _ => {
                    return Err(SessionRequestError::invalid(
                        "Unsupported session tool result content.",
                        Some("events"),
                    ));
                }
            }
        }
    }
    Ok(output)
}

impl SessionItem {
    /// The engine collects new inputs before outputs. Put hosted answers next to
    /// their matching calls while leaving client-provided input in its original order.
    pub(crate) fn order_turn(mut items: Vec<InOutItem>) -> Vec<InOutItem> {
        let Some(first_output) = items.iter().position(|item| matches!(item, InOutItem::Output(_))) else {
            return items;
        };
        if first_output == 0 {
            return items;
        }
        let mut ordered = Vec::with_capacity(items.len());
        for output in items.split_off(first_output) {
            let answer = match &output {
                InOutItem::Output(OutputItem::FunctionCall(call)) => items.iter().position(|item| {
                    matches!(item, InOutItem::Input(InputItem::FunctionCallOutput(result)) if call.call_id == result.call_id)
                }),
                _ => None,
            };
            ordered.push(output);
            if let Some(index) = answer {
                ordered.push(items.remove(index));
            }
        }
        items.extend(ordered);
        items
    }
}
