//! The Sessions wire form of a session item.

use crate::types::io::{
    AgentMessageContent, AgentSessionCall, CreateSubagent, InputAgentMessage, InterruptSubagent, SendSubagentInput,
    WaitForSubagents,
};
use rmcp::model::{CallToolResult, Content};
use serde::{Deserialize, Serialize, Serializer, ser::Error as SerError};
use serde_json::{Error as JsonError, Map, Value};

use super::{SessionItem, execution_id, object_arguments};
use crate::types::event::MessageStatus;
use crate::types::io::input::{
    FunctionToolResultMessage, InputFunctionToolCall, InputMessageContent, ToolCallOutput, ToolOutputContent,
};
use crate::types::io::output::{
    McpCall, McpCallError, McpCallStatus, MessagePhase, ReasoningOutput, WebSearchAction, WebSearchCall,
    WebSearchCallStatus,
};
use crate::types::io::{GatewayCallStatus, ReasoningStatus, ReasoningSummaryContent};
use crate::types::io::{InOutItem, InputContent, InputItem, InputMessage, InputTextContent};
use crate::utils::common::{deserialize_from_str, serialize_to_string};
#[cfg(feature = "openapi")]
use utoipa::{
    PartialSchema, ToSchema,
    openapi::{RefOr, schema::Schema},
};

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub(super) struct SessionItemWire {
    id: String,
    turn_id: String,
    #[serde(flatten)]
    data: ItemWire,
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
enum ItemWire {
    CreateSubagentCall {
        status: GatewayCallStatus,
        #[serde(flatten)]
        parameters: CreateSubagent,
    },
    SendSubagentInputCall {
        status: GatewayCallStatus,
        #[serde(flatten)]
        parameters: SendSubagentInput,
    },
    WaitForSubagentsCall {
        status: GatewayCallStatus,
        #[serde(flatten)]
        parameters: WaitForSubagents,
    },
    InterruptSubagentCall {
        status: GatewayCallStatus,
        #[serde(flatten)]
        parameters: InterruptSubagent,
    },
    AgentMessage {
        sender_agent_id: String,
        recipient_agent_id: String,
        content: Vec<AgentMessageContent>,
    },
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
            InputItem::CreateSubagentCall(call) => ItemWire::CreateSubagentCall {
                status: call.status,
                parameters: call.parameters,
            },
            InputItem::SendSubagentInputCall(call) => ItemWire::SendSubagentInputCall {
                status: call.status,
                parameters: call.parameters,
            },
            InputItem::WaitForSubagentsCall(call) => ItemWire::WaitForSubagentsCall {
                status: call.status,
                parameters: call.parameters,
            },
            InputItem::InterruptSubagentCall(call) => ItemWire::InterruptSubagentCall {
                status: call.status,
                parameters: call.parameters,
            },
            InputItem::AgentMessage(message) => ItemWire::AgentMessage {
                sender_agent_id: message.author,
                recipient_agent_id: message.recipient,
                content: message.content,
            },
            InputItem::Message(mut message) => {
                message.phase = message
                    .phase
                    .or_else(|| matches!(item.data, InOutItem::Output(_)).then_some(MessagePhase::FinalAnswer));
                ItemWire::from(message)
            }
            InputItem::FunctionCall(call) => ItemWire::FunctionCall {
                call_id: execution_id(&call.call_id),
                name: call.name,
                arguments: object_arguments(&call.arguments).unwrap_or_default(),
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
                arguments: object_arguments(&call.arguments).unwrap_or_default(),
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
        let failed = matches!(
            &item.data,
            ItemWire::FunctionCall {
                status: GatewayCallStatus::Failed,
                ..
            } | ItemWire::FunctionCallOutput {
                status: GatewayCallStatus::Failed,
                ..
            }
        );
        let tool_error = match &item.data {
            ItemWire::FunctionCallOutput { error, .. } => error.clone(),
            _ => None,
        };
        let data = InOutItem::Input(item.data.into_input(&item.id)?);
        Ok(Self {
            id: item.id,
            turn_id: item.turn_id,
            data,
            failed,
            tool_error,
        })
    }
}

impl ItemWire {
    fn into_input(self, id: &str) -> Result<InputItem, JsonError> {
        Ok(match self {
            ItemWire::CreateSubagentCall { status, parameters } => {
                InputItem::CreateSubagentCall(AgentSessionCall::new(id.to_owned(), status, parameters))
            }
            ItemWire::SendSubagentInputCall { status, parameters } => {
                InputItem::SendSubagentInputCall(AgentSessionCall::new(id.to_owned(), status, parameters))
            }
            ItemWire::WaitForSubagentsCall { status, parameters } => {
                InputItem::WaitForSubagentsCall(AgentSessionCall::new(id.to_owned(), status, parameters))
            }
            ItemWire::InterruptSubagentCall { status, parameters } => {
                InputItem::InterruptSubagentCall(AgentSessionCall::new(id.to_owned(), status, parameters))
            }
            ItemWire::AgentMessage {
                sender_agent_id,
                recipient_agent_id,
                content,
            } => InputItem::AgentMessage(InputAgentMessage {
                id: Some(id.to_owned()),
                author: sender_agent_id,
                recipient: recipient_agent_id,
                content,
                agent: None,
            }),
            ItemWire::Message {
                role,
                content,
                status,
                phase,
            } => InputItem::Message(InputMessage {
                id: Some(id.to_owned()),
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
            } => InputItem::FunctionCall(InputFunctionToolCall {
                id: Some(id.to_owned()),
                call_id,
                name,
                arguments: serialize_to_string(&arguments)?,
                status: Some(message_status(status)),
                agent: None,
                namespace: None,
                async_execution: false,
            }),
            ItemWire::FunctionCallOutput {
                call_id,
                status,
                output,
                error,
            } => {
                let output = if status == GatewayCallStatus::Failed {
                    ToolCallOutput::Text(error.unwrap_or_default())
                } else {
                    ToolCallOutput::Content(output.unwrap_or_default())
                };
                InputItem::FunctionCallOutput(FunctionToolResultMessage {
                    id: Some(id.to_owned()),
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
                id.to_owned(),
                server_label,
                name,
                serialize_to_string(&arguments)?,
                status,
                output.as_ref().map(serialize_to_string).transpose()?,
                error.map(McpCallError::Text),
            )),
            ItemWire::WebSearchCall { status, action } => InputItem::WebSearchCall(WebSearchCall {
                id: id.to_owned(),
                agent: None,
                status,
                action,
            }),
            ItemWire::Reasoning { summary, status } => InputItem::Reasoning(ReasoningOutput {
                summary,
                status: Some(status),
                ..ReasoningOutput::new(id.to_owned())
            }),
        })
    }
}

impl From<InputMessage> for ItemWire {
    fn from(message: InputMessage) -> Self {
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
        Self::Message {
            role: message.role,
            content,
            status: message.status.unwrap_or(MessageStatus::Completed),
            phase: message.phase,
        }
    }
}

/// A Sessions call has no incomplete status; a call that stopped before it finished never ran.
fn tool_status(status: Option<MessageStatus>, failed: bool) -> GatewayCallStatus {
    match status {
        _ if failed => GatewayCallStatus::Failed,
        Some(MessageStatus::InProgress) => GatewayCallStatus::InProgress,
        Some(MessageStatus::Completed) | None => GatewayCallStatus::Completed,
        Some(MessageStatus::Incomplete) => GatewayCallStatus::Failed,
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
