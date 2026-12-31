//! Conversion of stored output to continuation input and history bookkeeping.

use super::OutputItem;
use crate::types::event::MessageStatus;
use crate::types::io::input::{InputFunctionToolCall, InputToolSearchCall};
use crate::types::io::{ComputerCallStatus, InputItem, ShellCallStatus};
use crate::types::tools::ToolSearchStatus;

impl OutputItem {
    /// Shapes a stored output item as continuation input.
    /// Tool items keep their public types; `ResponsesInput::normalized_model_input` lowers them
    /// to function calls for the model. MCP list metadata is retained here and removed by
    /// `ResponsesInput::model_input`.
    #[must_use]
    pub fn to_input_item(&self) -> Option<InputItem> {
        match self {
            Self::Message(message) => Some(InputItem::Message(message.clone().into())),
            Self::Reasoning(reasoning) => Some(InputItem::Reasoning(reasoning.clone())),
            Self::FunctionCall(call) => Some(InputItem::FunctionCall(InputFunctionToolCall::from(call.clone()))),
            Self::ToolSearchCall(call) => InputToolSearchCall::try_from(call).ok().map(InputItem::ToolSearchCall),
            Self::ToolSearchOutput(output) => Some(InputItem::ToolSearchOutput(output.clone())),
            Self::CustomToolCall(call) => Some(InputItem::CustomToolCall(call.clone())),
            Self::ShellCall(call) => Some(InputItem::ShellCall(call.clone())),
            Self::ComputerCall(call) => Some(InputItem::ComputerCall(call.clone())),
            Self::FileSearchCall(call) => {
                let mut call = call.clone();
                call.omit_results = false;
                Some(InputItem::FileSearchCall(call))
            }
            Self::WebSearchCall(call) => Some(InputItem::WebSearchCall(call.clone())),
            Self::McpCall(call) => Some(InputItem::McpCall(call.clone())),
            Self::CodeInterpreterCall(call) => Some(InputItem::CodeInterpreterCall(call.clone())),
            Self::McpListTools(list_tools) => Some(InputItem::McpListTools(list_tools.clone())),
            Self::McpApprovalRequest(request) => Some(InputItem::McpApprovalRequest(request.clone())),
            Self::Compaction(item) => Some(InputItem::Compaction(item.clone())),
            Self::MultiAgentCall(item) => Some(InputItem::MultiAgentCall(item.clone().into())),
            Self::CreateSubagentCall(item) => Some(InputItem::CreateSubagentCall(item.clone())),
            Self::SendSubagentInputCall(item) => Some(InputItem::SendSubagentInputCall(item.clone())),
            Self::WaitForSubagentsCall(item) => Some(InputItem::WaitForSubagentsCall(item.clone())),
            Self::InterruptSubagentCall(item) => Some(InputItem::InterruptSubagentCall(item.clone())),

            Self::MultiAgentCallOutput(item) => Some(InputItem::MultiAgentCallOutput(item.clone().into())),
            Self::AgentMessage(item) => Some(InputItem::AgentMessage(item.clone().into())),
            Self::Unknown { .. } => None,
        }
    }

    /// Marks a call that never ran `incomplete` and returns its call ID; other items are unchanged.
    pub(crate) fn mark_call_incomplete(&mut self) -> Option<&str> {
        match self {
            Self::FunctionCall(call) => {
                call.status = MessageStatus::Incomplete;
                Some(&call.call_id)
            }
            Self::CustomToolCall(call) => {
                call.status = Some(MessageStatus::Incomplete);
                Some(&call.call_id)
            }
            Self::ShellCall(call) => {
                call.status = Some(ShellCallStatus::Incomplete);
                Some(&call.call_id)
            }
            Self::ComputerCall(call) => {
                call.status = Some(ComputerCallStatus::Incomplete);
                Some(&call.call_id)
            }
            Self::ToolSearchCall(call) => {
                call.status = ToolSearchStatus::Incomplete;
                call.call_id.as_deref()
            }
            _ => None,
        }
    }
}
