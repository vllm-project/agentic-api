//! Calls the model did not finish, for example at the token limit: nothing runs them, and nothing waits for them.

use super::{ComputerCallStatus, FunctionToolCall, InputItem, OutputItem, ShellCallStatus};
use crate::types::event::MessageStatus;
use crate::types::tools::ToolSearchStatus;

impl FunctionToolCall {
    pub(crate) fn is_cut_off(&self) -> bool {
        self.status == MessageStatus::Incomplete
    }

    /// The error that answers a call the gateway would run, when the call was cut off and must not run.
    pub(crate) fn cut_off_error(&self) -> Option<&'static str> {
        self.is_cut_off()
            .then_some("the call was cut off before its arguments were complete")
    }
}

impl InputItem {
    /// Whether the conversation may continue without this call's output, which is still accepted: the call is async, or
    /// it was cut off, so there is nothing to run.
    #[must_use]
    pub(crate) fn output_is_optional(&self) -> bool {
        self.is_async_call() || self.is_cut_off_call()
    }

    /// Whether the item is a call the model did not finish.
    #[must_use]
    pub(crate) fn is_cut_off_call(&self) -> bool {
        match self {
            Self::FunctionCall(call) => call.status == Some(MessageStatus::Incomplete),
            Self::CustomToolCall(call) => call.status == Some(MessageStatus::Incomplete),
            Self::ShellCall(call) => call.status == Some(ShellCallStatus::Incomplete),
            Self::ComputerCall(call) => call.status == Some(ComputerCallStatus::Incomplete),
            Self::ToolSearchCall(call) => call.status == ToolSearchStatus::Incomplete,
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
            | Self::ToolSearchOutput(_)
            | Self::CustomToolCallOutput(_)
            | Self::ShellCallOutput(_)
            | Self::ComputerCallOutput(_)
            | Self::Reasoning(_)
            | Self::McpListTools(_)
            | Self::Compaction(_)
            | Self::ItemReference { .. }
            | Self::CompactionTrigger
            | Self::FileSearchCall(_)
            | Self::WebSearchCall(_)
            | Self::McpCall(_)
            | Self::McpApprovalRequest(_)
            | Self::McpApprovalResponse(_) => false,
        }
    }
}

impl OutputItem {
    /// Whether the conversation may continue without this call's output (see [`InputItem::output_is_optional`]).
    #[must_use]
    pub(crate) fn output_is_optional(&self) -> bool {
        self.is_async_call() || self.is_cut_off_call()
    }

    fn is_cut_off_call(&self) -> bool {
        match self {
            Self::FunctionCall(call) => call.is_cut_off(),
            Self::CustomToolCall(call) => call.status == Some(MessageStatus::Incomplete),
            Self::ShellCall(call) => call.status == Some(ShellCallStatus::Incomplete),
            Self::ComputerCall(call) => call.status == Some(ComputerCallStatus::Incomplete),
            Self::ToolSearchCall(call) => call.status == ToolSearchStatus::Incomplete,
            Self::ToolSearchOutput(_)
            | Self::Message(_)
            | Self::CodeInterpreterCall(_)
            | Self::FileSearchCall(_)
            | Self::WebSearchCall(_)
            | Self::McpCall(_)
            | Self::McpListTools(_)
            | Self::Reasoning(_)
            | Self::Compaction(_)
            | Self::McpApprovalRequest(_)
            | Self::CreateSubagentCall(_)
            | Self::SendSubagentInputCall(_)
            | Self::WaitForSubagentsCall(_)
            | Self::InterruptSubagentCall(_)
            | Self::MultiAgentCall(_)
            | Self::MultiAgentCallOutput(_)
            | Self::AgentMessage(_)
            | Self::Unknown { .. } => false,
        }
    }
}
