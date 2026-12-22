//! Session history and its conversion to the shared inference input types.

use crate::types::io::InputImageContent;
use crate::types::io::input::ToolOutputContent;
use crate::types::io::output::{McpCall, McpCallError};

use super::server_items::{SessionMcpResult, SessionWebSearchAction};
use crate::types::io::output::{McpCallStatus, WebSearchCallStatus};
use crate::types::io::reasoning::{ReasoningStatus, ReasoningSummaryContent};
use rmcp::model::CallToolResult;
use serde::ser::Error as _;

use serde::{Deserialize, Serialize};
use serde_json::{Error as JsonError, Map, Value};

use super::requests::SessionRequestError;
use crate::types::event::MessageStatus;
use crate::types::io::input::{FunctionToolResultMessage, InputFunctionToolCall, InputMessageContent, ToolCallOutput};
use crate::types::io::output::{MessagePhase, OutputMessageContent};
use crate::types::io::{InOutItem, InputContent, InputItem, InputMessage, InputTextContent, OutputItem};
use crate::utils::common::{deserialize_from_str, serialize_to_string, uuid7_str};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionContent {
    InputText { text: String },
    OutputText { text: String },
    InputImage { image_url: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionItem {
    pub id: String,
    pub turn_id: String,
    #[serde(flatten)]
    pub data: SessionItemData,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum SessionFunctionStatus {
    InProgress,
    Completed,
    Failed,
}

impl From<MessageStatus> for SessionFunctionStatus {
    fn from(status: MessageStatus) -> Self {
        match status {
            MessageStatus::InProgress => Self::InProgress,
            MessageStatus::Completed => Self::Completed,
        }
    }
}

impl From<SessionFunctionStatus> for MessageStatus {
    fn from(status: SessionFunctionStatus) -> Self {
        match status {
            SessionFunctionStatus::InProgress => Self::InProgress,
            SessionFunctionStatus::Completed | SessionFunctionStatus::Failed => Self::Completed,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionItemData {
    WebSearchCall {
        status: WebSearchCallStatus,
        action: SessionWebSearchAction,
    },
    McpCall {
        server_label: String,
        name: String,
        arguments: Map<String, Value>,
        status: McpCallStatus,
        output: Option<SessionMcpResult>,
        error: Option<String>,
    },
    Reasoning {
        summary: Vec<ReasoningSummaryContent>,
        status: ReasoningStatus,
    },
    Message {
        role: String,
        content: Vec<SessionContent>,
        status: MessageStatus,
        phase: Option<MessagePhase>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: Map<String, Value>,
        status: SessionFunctionStatus,
    },
    FunctionCallOutput {
        call_id: String,
        status: SessionFunctionStatus,
        output: Option<Vec<SessionContent>>,
        error: Option<String>,
    },
}

impl SessionContent {
    /// # Errors
    /// Returns an error for server-owned items or unserializable arguments.
    #[must_use]
    pub fn into_input(self) -> InputContent {
        match self {
            Self::InputText { text } | Self::OutputText { text } => {
                InputContent::InputText(InputTextContent::new(text))
            }
            Self::InputImage { image_url } => InputContent::InputImage(InputImageContent {
                image_url: Some(image_url),
                ..Default::default()
            }),
        }
    }

    /// # Errors
    /// Returns an error for unsupported content or an image without a URL.
    pub fn from_input(content: InputContent) -> Result<Self, SessionRequestError> {
        match content {
            InputContent::InputText(text) => Ok(Self::InputText { text: text.text }),
            InputContent::InputImage(image) => image
                .image_url
                .map(|image_url| Self::InputImage { image_url })
                .ok_or_else(|| SessionRequestError::invalid("Session image input requires image_url.", Some("input"))),
            _ => Err(SessionRequestError::invalid(
                "This session input content is not supported.",
                Some("input"),
            )),
        }
    }
}

impl SessionItem {
    /// Apply session-specific client tool failure metadata to shared history.
    pub fn apply_tool_error(&mut self, error: Option<String>) {
        match &mut self.data {
            SessionItemData::FunctionCall { status, .. } => *status = SessionFunctionStatus::Failed,
            SessionItemData::FunctionCallOutput {
                status,
                output,
                error: target,
                ..
            } => {
                *status = SessionFunctionStatus::Failed;
                *output = None;
                *target = error;
            }
            _ => {}
        }
    }

    /// # Errors
    /// Returns an error for unsupported message content.
    pub fn from_message(message: InputMessage, turn_id: &str) -> Result<Self, SessionRequestError> {
        let content = match message.content {
            InputMessageContent::Text(text) => vec![SessionContent::InputText { text }],
            InputMessageContent::Parts(parts) => parts
                .into_iter()
                .map(SessionContent::from_input)
                .collect::<Result<_, _>>()?,
        };
        Ok(Self {
            id: message.id.unwrap_or_else(|| uuid7_str("msg_")),
            turn_id: turn_id.into(),
            data: SessionItemData::Message {
                role: message.role,
                content,
                status: MessageStatus::Completed,
                phase: message.phase,
            },
        })
    }

    /// # Errors
    /// Returns an error for unsupported output or malformed tool data.
    pub fn from_output(output: OutputItem, turn_id: &str) -> Result<Option<Self>, SessionRequestError> {
        let (id, data) = match output {
            OutputItem::Message(message) => {
                let content = message
                    .content
                    .into_iter()
                    .map(|part| match part {
                        OutputMessageContent::InputText(part) => SessionContent::InputText { text: part.text },
                        OutputMessageContent::OutputText(part) => SessionContent::OutputText { text: part.text },
                    })
                    .collect();
                (
                    message.id,
                    SessionItemData::Message {
                        role: message.role,
                        content,
                        status: message.status,
                        phase: message.phase.or(Some(MessagePhase::FinalAnswer)),
                    },
                )
            }
            OutputItem::FunctionCall(call) => {
                let arguments = if call.arguments.is_empty() {
                    Map::new()
                } else {
                    deserialize_from_str(&call.arguments)
                        .map_err(|_| SessionRequestError::invalid("Function arguments must be a JSON object.", None))?
                };
                let call_id = format!("exec_{}", call.call_id);
                (
                    call_id.clone(),
                    SessionItemData::FunctionCall {
                        call_id,
                        name: call.name,
                        arguments,
                        status: call.status.into(),
                    },
                )
            }
            OutputItem::WebSearchCall(call) => (
                format!("exec_{}", call.id),
                SessionItemData::WebSearchCall {
                    status: call.status,
                    action: call.action.into(),
                },
            ),
            OutputItem::McpCall(call) => mcp_item(call)?,
            OutputItem::McpListTools(_) => return Ok(None),
            OutputItem::Reasoning(reasoning) => (
                reasoning.id,
                SessionItemData::Reasoning {
                    summary: reasoning.summary,
                    status: reasoning.status.unwrap_or(ReasoningStatus::Completed),
                },
            ),
            _ => {
                return Err(SessionRequestError::invalid(
                    "This output item is not supported by managed sessions.",
                    None,
                ));
            }
        };
        Ok(Some(Self {
            id,
            turn_id: turn_id.into(),
            data,
        }))
    }

    /// # Errors
    /// Returns an error for server-owned items or unserializable arguments.
    pub fn into_input(self) -> Result<InputItem, JsonError> {
        match self.data {
            SessionItemData::WebSearchCall { .. }
            | SessionItemData::McpCall { .. }
            | SessionItemData::Reasoning { .. } => {
                Err(JsonError::custom("server output cannot be submitted as session input"))
            }
            SessionItemData::Message {
                role,
                content,
                status,
                phase,
            } => Ok(InputItem::Message(InputMessage {
                id: Some(self.id),
                role,
                content: InputMessageContent::Parts(content.into_iter().map(SessionContent::into_input).collect()),
                status: Some(status),
                phase,
                ..InputMessage::default()
            })),
            SessionItemData::FunctionCall {
                call_id,
                name,
                arguments,
                status,
            } => Ok(InputItem::FunctionCall(InputFunctionToolCall {
                id: Some(self.id),
                call_id: call_id.strip_prefix("exec_").unwrap_or(&call_id).to_owned(),
                name,
                arguments: serialize_to_string(&arguments)?,
                status: Some(status.into()),
                namespace: None,
                agent: None,
                async_execution: false,
            })),
            SessionItemData::FunctionCallOutput {
                call_id,
                status,
                output,
                error,
            } => {
                let output = if let Some(error) = error {
                    ToolCallOutput::Text(error)
                } else {
                    ToolCallOutput::Content(
                        output
                            .unwrap_or_default()
                            .into_iter()
                            .map(|part| match part {
                                SessionContent::InputText { text } | SessionContent::OutputText { text } => {
                                    ToolOutputContent::InputText(InputTextContent::new(text))
                                }
                                SessionContent::InputImage { image_url } => {
                                    ToolOutputContent::InputImage(InputImageContent {
                                        image_url: Some(image_url),
                                        ..Default::default()
                                    })
                                }
                            })
                            .collect(),
                    )
                };
                Ok(InputItem::FunctionCallOutput(FunctionToolResultMessage {
                    id: Some(self.id),
                    call_id: call_id.strip_prefix("exec_").unwrap_or(&call_id).to_owned(),
                    status: Some(status.into()),
                    output,
                }))
            }
        }
    }

    /// # Errors
    /// Returns an error for unsupported or malformed stored items.
    pub fn from_canonical(item: InOutItem, turn_id: &str) -> Result<Option<Self>, SessionRequestError> {
        match item {
            InOutItem::Output(output) => Self::from_output(output, turn_id),
            InOutItem::Input(InputItem::Message(message)) => Self::from_message(message, turn_id).map(Some),
            InOutItem::Input(InputItem::FunctionCallOutput(result)) => {
                let output = match result.output {
                    ToolCallOutput::Text(text) => vec![SessionContent::InputText { text }],
                    ToolCallOutput::Content(parts) => parts
                        .into_iter()
                        .map(|part| match part {
                            ToolOutputContent::InputText(text) => Ok(SessionContent::InputText { text: text.text }),
                            ToolOutputContent::InputImage(image) => image
                                .image_url
                                .map(|image_url| SessionContent::InputImage { image_url })
                                .ok_or_else(|| SessionRequestError::invalid("Missing image URL.", None)),
                            ToolOutputContent::InputFile(_) => {
                                Err(SessionRequestError::invalid("Unsupported session tool output.", None))
                            }
                        })
                        .collect::<Result<_, _>>()?,
                };
                let source_id = result.id.unwrap_or_else(|| uuid7_str("fco_"));
                Ok(Some(Self {
                    id: format!("fco_{source_id}"),
                    turn_id: turn_id.into(),
                    data: SessionItemData::FunctionCallOutput {
                        call_id: format!("exec_{}", result.call_id),
                        status: result.status.unwrap_or(MessageStatus::Completed).into(),
                        output: Some(output),
                        error: None,
                    },
                }))
            }
            InOutItem::Input(_) => Ok(None),
        }
    }
}

fn mcp_item(call: McpCall) -> Result<(String, SessionItemData), SessionRequestError> {
    let arguments = if call.arguments.is_empty() {
        Map::new()
    } else {
        deserialize_from_str(&call.arguments)
            .map_err(|_| SessionRequestError::invalid("MCP arguments must be an object.", None))?
    };
    let output = call
        .output
        .as_deref()
        .map(deserialize_from_str::<CallToolResult>)
        .transpose()
        .map_err(|_| SessionRequestError::invalid("MCP output is missing its structured result.", None))?
        .map(SessionMcpResult::from);
    let error = call.error.map(|error| match error {
        McpCallError::Text(text) => text,
        McpCallError::ToolExecution(error) => error
            .content
            .into_iter()
            .map(|content| content.text)
            .collect::<Vec<_>>()
            .join("\n"),
        McpCallError::Unknown(error) => error.to_string(),
    });
    Ok((
        format!("exec_{}", call.id),
        SessionItemData::McpCall {
            server_label: call.server_label,
            name: call.name,
            arguments,
            status: call.status.unwrap_or(McpCallStatus::Completed),
            output,
            error,
        },
    ))
}
