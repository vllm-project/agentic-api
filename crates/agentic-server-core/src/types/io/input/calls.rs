//! Client tool call identity on input items: which call an item is, and which call it answers.

use super::InputItem;

impl InputItem {
    /// Sessions coordination output is stored with the shared codec, but is not client input.
    pub(crate) const fn session_call_type(&self) -> Option<&'static str> {
        match self {
            Self::CreateSubagentCall(_) => Some("create_subagent_call"),
            Self::SendSubagentInputCall(_) => Some("send_subagent_input_call"),
            Self::WaitForSubagentsCall(_) => Some("wait_for_subagents_call"),
            Self::InterruptSubagentCall(_) => Some("interrupt_subagent_call"),
            _ => None,
        }
    }

    /// The `call_id` of a replayed client call item; `None` for every other item, including the
    /// outputs that answer calls (see [`Self::output_call_id`]).
    #[must_use]
    pub(crate) fn call_id(&self) -> Option<&str> {
        match self {
            Self::FunctionCall(call) => Some(&call.call_id),
            Self::ToolSearchCall(call) => call.call_id.as_deref(),
            Self::CustomToolCall(call) => Some(&call.call_id),
            Self::ShellCall(call) => Some(&call.call_id),
            Self::ComputerCall(call) => Some(&call.call_id),
            Self::CreateSubagentCall(_)
            | Self::SendSubagentInputCall(_)
            | Self::WaitForSubagentsCall(_)
            | Self::InterruptSubagentCall(_)
            | Self::MultiAgentCall(_)
            | Self::MultiAgentCallOutput(_)
            | Self::AgentMessage(_)
            | Self::Message(_)
            | Self::FileSearchCall(_)
            | Self::WebSearchCall(_)
            | Self::McpCall(_)
            | Self::CodeInterpreterCall(_)
            | Self::FunctionCallOutput(_)
            | Self::ToolSearchOutput(_)
            | Self::CustomToolCallOutput(_)
            | Self::ShellCallOutput(_)
            | Self::ComputerCallOutput(_)
            | Self::Reasoning(_)
            | Self::McpListTools(_)
            | Self::McpApprovalRequest(_)
            | Self::McpApprovalResponse(_)
            | Self::Compaction(_)
            | Self::ItemReference { .. }
            | Self::CompactionTrigger => None,
        }
    }

    /// The `call_id` that a client tool output answers; `None` for every other item, including
    /// the calls themselves (see [`Self::call_id`]).
    #[must_use]
    pub(crate) fn output_call_id(&self) -> Option<&str> {
        match self {
            Self::FunctionCallOutput(output) => Some(&output.call_id),
            Self::ToolSearchOutput(output) => output.call_id.as_deref(),
            Self::CustomToolCallOutput(output) => Some(&output.call_id),
            Self::ShellCallOutput(output) => Some(&output.call_id),
            Self::ComputerCallOutput(output) => Some(&output.call_id),
            // Multi-agent outputs belong to the coordinator, not to a client call.
            Self::FileSearchCall(_)
            | Self::WebSearchCall(_)
            | Self::McpCall(_)
            | Self::CreateSubagentCall(_)
            | Self::SendSubagentInputCall(_)
            | Self::WaitForSubagentsCall(_)
            | Self::InterruptSubagentCall(_)
            | Self::MultiAgentCall(_)
            | Self::MultiAgentCallOutput(_)
            | Self::AgentMessage(_)
            | Self::Message(_)
            | Self::FunctionCall(_)
            | Self::CodeInterpreterCall(_)
            | Self::ToolSearchCall(_)
            | Self::CustomToolCall(_)
            | Self::ShellCall(_)
            | Self::ComputerCall(_)
            | Self::Reasoning(_)
            | Self::McpListTools(_)
            | Self::McpApprovalRequest(_)
            | Self::McpApprovalResponse(_)
            | Self::Compaction(_)
            | Self::ItemReference { .. }
            | Self::CompactionTrigger => None,
        }
    }

    /// Whether the item is a call to an async tool. Only function and custom tools accept `async`.
    #[must_use]
    pub(crate) fn is_async_call(&self) -> bool {
        match self {
            Self::FunctionCall(call) => call.async_execution,
            Self::CustomToolCall(call) => call.async_execution,
            Self::CreateSubagentCall(_)
            | Self::SendSubagentInputCall(_)
            | Self::WaitForSubagentsCall(_)
            | Self::InterruptSubagentCall(_)
            | Self::MultiAgentCall(_)
            | Self::MultiAgentCallOutput(_)
            | Self::AgentMessage(_)
            | Self::Message(_)
            | Self::CodeInterpreterCall(_)
            | Self::FunctionCallOutput(_)
            | Self::ToolSearchCall(_)
            | Self::ToolSearchOutput(_)
            | Self::CustomToolCallOutput(_)
            | Self::ShellCall(_)
            | Self::ShellCallOutput(_)
            | Self::ComputerCall(_)
            | Self::ComputerCallOutput(_)
            | Self::Reasoning(_)
            | Self::McpListTools(_)
            | Self::McpApprovalRequest(_)
            | Self::McpApprovalResponse(_)
            | Self::Compaction(_)
            | Self::ItemReference { .. }
            | Self::CompactionTrigger
            | Self::FileSearchCall(_)
            | Self::WebSearchCall(_)
            | Self::McpCall(_) => false,
        }
    }
}
