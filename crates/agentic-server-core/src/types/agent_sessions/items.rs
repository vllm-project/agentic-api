//! Sessions add ownership and wire presentation to the shared canonical history item.

use rmcp::model::{CallToolResult, Content};
use serde::{Deserialize, Serialize, Serializer, ser::Error as SerError};
use serde_json::{Error as JsonError, Map, Value};

use super::requests::SessionRequestError;
use crate::types::event::MessageStatus;
use crate::types::io::input::{
    FunctionToolResultMessage, InputFunctionToolCall, InputMessageContent, ToolCallOutput, ToolOutputContent,
};
use crate::types::io::output::{
    McpCall, McpCallError, McpCallStatus, MessagePhase, ReasoningOutput, WebSearchAction, WebSearchCall,
    WebSearchCallStatus,
};
use crate::types::io::{GatewayCallStatus, ReasoningStatus, ReasoningSummaryContent};
use crate::types::io::{InOutItem, InputContent, InputItem, InputMessage, InputTextContent, OutputItem};
use crate::utils::common::{deserialize_from_str, serialize_to_string, uuid7_str};
#[cfg(feature = "openapi")]
use utoipa::{
    PartialSchema, ToSchema,
    openapi::{RefOr, schema::Schema},
};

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
    /// Returns an error for unsupported output or malformed tool arguments.
    pub(crate) fn from_output(output: OutputItem, turn_id: &str) -> Result<Option<Self>, SessionRequestError> {
        let id = match &output {
            OutputItem::Message(item) => item.id.clone(),
            OutputItem::FunctionCall(call) => execution_id(&call.call_id),
            OutputItem::WebSearchCall(call) => execution_id(&call.id),
            OutputItem::McpCall(call) => execution_id(&call.id),
            OutputItem::Reasoning(item) => item.id.clone(),
            OutputItem::McpListTools(_) | OutputItem::ToolSearchCall(_) | OutputItem::ToolSearchOutput(_) => {
                return Ok(None);
            }
            _ => {
                return Err(SessionRequestError::invalid(
                    "This output item is not supported by managed sessions.",
                    None,
                ));
            }
        };
        let mut data = InOutItem::Output(output);
        data.set_id(id.clone());
        if let InOutItem::Output(OutputItem::FunctionCall(call)) = &mut data {
            call.call_id.clone_from(&id);
        }
        Ok(Some(Self {
            id,
            turn_id: turn_id.into(),
            data,
            failed: false,
            tool_error: None,
        }))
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
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
struct SessionItemWire {
    id: String,
    turn_id: String,
    #[serde(flatten)]
    data: ItemWire,
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
enum ItemWire {
    Message {
        role: String,
        content: Vec<InputContent>,
        status: MessageStatus,
        phase: Option<MessagePhase>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: Map<String, Value>,
        status: GatewayCallStatus,
    },
    FunctionCallOutput {
        call_id: String,
        status: GatewayCallStatus,
        output: Option<Vec<ToolOutputContent>>,
        error: Option<String>,
    },
    McpCall {
        server_label: String,
        name: String,
        arguments: Map<String, Value>,
        status: McpCallStatus,
        output: Option<McpResult>,
        error: Option<String>,
    },
    WebSearchCall {
        status: WebSearchCallStatus,
        action: WebSearchAction,
    },
    Reasoning {
        summary: Vec<ReasoningSummaryContent>,
        status: ReasoningStatus,
    },
}

impl Serialize for SessionItem {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SessionItemWire::try_from(self)
            .map_err(S::Error::custom)?
            .serialize(serializer)
    }
}

#[cfg(feature = "openapi")]
impl PartialSchema for SessionItem {
    fn schema() -> RefOr<Schema> {
        SessionItemWire::schema()
    }
}
#[cfg(feature = "openapi")]
impl ToSchema for SessionItem {
    fn schemas(schemas: &mut Vec<(String, RefOr<Schema>)>) {
        SessionItemWire::schemas(schemas);
    }
}

impl TryFrom<&SessionItem> for SessionItemWire {
    type Error = JsonError;
    fn try_from(item: &SessionItem) -> Result<Self, Self::Error> {
        let data = match item.clone().into_input()? {
            InputItem::Message(message) => {
                let content = match message.content {
                    InputMessageContent::Text(text) => vec![InputContent::InputText(InputTextContent::new(text))],
                    InputMessageContent::Parts(mut parts) => {
                        for part in &mut parts {
                            match part {
                                InputContent::InputText(text) | InputContent::OutputText(text) => text.extra.clear(),
                                InputContent::InputImage(image) => {
                                    image.detail = None;
                                    image.file_id = None;
                                    image.extra.clear();
                                }
                                _ => {}
                            }
                        }
                        parts
                    }
                };
                ItemWire::Message {
                    role: message.role,
                    content,
                    status: message.status.unwrap_or(MessageStatus::Completed),
                    phase: message
                        .phase
                        .or_else(|| matches!(item.data, InOutItem::Output(_)).then_some(MessagePhase::FinalAnswer)),
                }
            }
            InputItem::FunctionCall(call) => ItemWire::FunctionCall {
                call_id: execution_id(&call.call_id),
                name: call.name,
                arguments: arguments(&call.arguments)?,
                status: tool_status(call.status, item.failed),
            },
            InputItem::FunctionCallOutput(result) => ItemWire::FunctionCallOutput {
                call_id: execution_id(&result.call_id),
                status: tool_status(result.status, item.failed),
                output: (!item.failed).then(|| match result.output {
                    ToolCallOutput::Text(text) => vec![ToolOutputContent::InputText(InputTextContent::new(text))],
                    ToolCallOutput::Content(parts) => parts,
                }),
                error: item.tool_error.clone(),
            },
            InputItem::McpCall(call) => ItemWire::McpCall {
                server_label: call.server_label,
                name: call.name,
                arguments: arguments(&call.arguments)?,
                status: call.status.unwrap_or(McpCallStatus::Completed),
                output: call
                    .output
                    .as_deref()
                    .map(deserialize_from_str::<CallToolResult>)
                    .transpose()?
                    .map(McpResult::from),
                error: call.error.map(|error| match error {
                    McpCallError::Text(text) => text,
                    McpCallError::ToolExecution(error) => error
                        .content
                        .into_iter()
                        .map(|part| part.text)
                        .collect::<Vec<_>>()
                        .join("\n"),
                    McpCallError::Unknown(error) => error.to_string(),
                }),
            },
            InputItem::WebSearchCall(mut call) => {
                if let WebSearchAction::Search(search) = &mut call.action {
                    // Sessions lists `queries` only for a group of searches and has no sources field.
                    if search.queries.as_ref().is_some_and(|queries| queries.len() <= 1) {
                        search.queries = None;
                    }
                    search.sources.clear();
                }
                ItemWire::WebSearchCall {
                    status: call.status,
                    action: call.action,
                }
            }
            InputItem::Reasoning(reasoning) => ItemWire::Reasoning {
                summary: reasoning.summary,
                status: reasoning.status.unwrap_or(ReasoningStatus::Completed),
            },
            _ => return Err(<JsonError as SerError>::custom("unsupported session item")),
        };
        Ok(Self {
            id: item.id.clone(),
            turn_id: item.turn_id.clone(),
            data,
        })
    }
}

impl TryFrom<SessionItemWire> for SessionItem {
    type Error = JsonError;
    fn try_from(item: SessionItemWire) -> Result<Self, Self::Error> {
        let mut failed = false;
        let mut tool_error = None;
        let input = match item.data {
            ItemWire::Message {
                role,
                content,
                status,
                phase,
            } => InputItem::Message(InputMessage {
                id: Some(item.id.clone()),
                role,
                content: InputMessageContent::Parts(content),
                status: Some(status),
                phase,
                ..InputMessage::default()
            }),
            ItemWire::FunctionCall {
                call_id,
                name,
                arguments,
                status,
            } => {
                failed = status == GatewayCallStatus::Failed;
                InputItem::FunctionCall(InputFunctionToolCall {
                    id: Some(item.id.clone()),
                    call_id,
                    name,
                    arguments: serialize_to_string(&arguments)?,
                    status: Some(message_status(status)),
                    agent: None,
                    namespace: None,
                    async_execution: false,
                })
            }
            ItemWire::FunctionCallOutput {
                call_id,
                status,
                output,
                error,
            } => {
                failed = status == GatewayCallStatus::Failed;
                let output = if failed {
                    ToolCallOutput::Text(error.clone().unwrap_or_default())
                } else {
                    ToolCallOutput::Content(output.unwrap_or_default())
                };
                tool_error = error;
                InputItem::FunctionCallOutput(FunctionToolResultMessage {
                    id: Some(item.id.clone()),
                    call_id,
                    status: Some(message_status(status)),
                    output,
                })
            }
            ItemWire::McpCall {
                server_label,
                name,
                arguments,
                status,
                output,
                error,
            } => InputItem::McpCall(McpCall::new(
                item.id.clone(),
                server_label,
                name,
                serialize_to_string(&arguments)?,
                status,
                output.as_ref().map(serialize_to_string).transpose()?,
                error.map(McpCallError::Text),
            )),
            ItemWire::WebSearchCall { status, action } => InputItem::WebSearchCall(WebSearchCall {
                id: item.id.clone(),
                agent: None,
                status,
                action,
            }),
            ItemWire::Reasoning { summary, status } => InputItem::Reasoning(ReasoningOutput {
                summary,
                status: Some(status),
                ..ReasoningOutput::new(item.id.clone())
            }),
        };
        Ok(Self {
            id: item.id,
            turn_id: item.turn_id,
            data: InOutItem::Input(input),
            failed,
            tool_error,
        })
    }
}

fn arguments(text: &str) -> Result<Map<String, Value>, JsonError> {
    if text.is_empty() {
        Ok(Map::new())
    } else {
        deserialize_from_str(text)
    }
}

fn tool_status(status: Option<MessageStatus>, failed: bool) -> GatewayCallStatus {
    if failed {
        GatewayCallStatus::Failed
    } else {
        match status {
            Some(MessageStatus::InProgress) => GatewayCallStatus::InProgress,
            Some(MessageStatus::Completed) | None => GatewayCallStatus::Completed,
        }
    }
}

fn message_status(status: GatewayCallStatus) -> MessageStatus {
    match status {
        GatewayCallStatus::InProgress => MessageStatus::InProgress,
        GatewayCallStatus::Completed | GatewayCallStatus::Failed => MessageStatus::Completed,
    }
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
struct McpResult {
    #[serde(rename = "_meta")]
    meta: Option<Map<String, Value>>,
    #[cfg_attr(feature = "openapi", schema(value_type = Vec<Object>))]
    content: Vec<Content>,
    #[serde(rename = "structuredContent")]
    structured_content: Option<Value>,
}

impl From<CallToolResult> for McpResult {
    fn from(result: CallToolResult) -> Self {
        Self {
            meta: result.meta.map(|meta| meta.0),
            content: result.content,
            structured_content: result.structured_content,
        }
    }
}

fn execution_id(id: &str) -> String {
    if id.starts_with("exec_") {
        id.to_owned()
    } else {
        format!("exec_{id}")
    }
}
