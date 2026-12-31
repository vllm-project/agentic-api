use crate::types::io::OutputItem;

/// The type of an output item received during streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SSEItemType {
    CreateSubagentCall,
    SendSubagentInputCall,
    WaitForSubagentsCall,
    InterruptSubagentCall,
    MultiAgentCall,
    MultiAgentCallOutput,
    AgentMessage,
    Reasoning,
    FunctionCall,
    CodeInterpreterCall,
    ToolSearchCall,
    ToolSearchOutput,
    CustomToolCall,
    FileSearchCall,
    WebSearchCall,
    McpApprovalRequest,
    McpCall,
    McpListTools,
    ShellCall,
    ComputerCall,
    Compaction,
    Message,
}

impl SSEItemType {
    pub(crate) fn is_collaboration(self) -> bool {
        matches!(
            self,
            Self::MultiAgentCall | Self::MultiAgentCallOutput | Self::AgentMessage
        )
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CreateSubagentCall => "create_subagent_call",
            Self::SendSubagentInputCall => "send_subagent_input_call",
            Self::WaitForSubagentsCall => "wait_for_subagents_call",
            Self::InterruptSubagentCall => "interrupt_subagent_call",
            Self::MultiAgentCall => "multi_agent_call",
            Self::MultiAgentCallOutput => "multi_agent_call_output",
            Self::AgentMessage => "agent_message",
            Self::Reasoning => "reasoning",
            Self::FunctionCall => "function_call",
            Self::CodeInterpreterCall => "code_interpreter_call",
            Self::ToolSearchCall => "tool_search_call",
            Self::ToolSearchOutput => "tool_search_output",
            Self::CustomToolCall => "custom_tool_call",
            Self::FileSearchCall => "file_search_call",
            Self::WebSearchCall => "web_search_call",
            Self::McpApprovalRequest => "mcp_approval_request",
            Self::McpCall => "mcp_call",
            Self::McpListTools => "mcp_list_tools",
            Self::ShellCall => "shell_call",
            Self::ComputerCall => "computer_call",
            Self::Compaction => "compaction",
            Self::Message => "message",
        }
    }
}

impl From<&str> for SSEItemType {
    fn from(s: &str) -> Self {
        s.parse().unwrap_or(Self::Message)
    }
}

impl std::str::FromStr for SSEItemType {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "create_subagent_call" => Ok(Self::CreateSubagentCall),
            "send_subagent_input_call" => Ok(Self::SendSubagentInputCall),
            "wait_for_subagents_call" => Ok(Self::WaitForSubagentsCall),
            "interrupt_subagent_call" => Ok(Self::InterruptSubagentCall),
            "multi_agent_call" => Ok(Self::MultiAgentCall),
            "multi_agent_call_output" => Ok(Self::MultiAgentCallOutput),
            "agent_message" => Ok(Self::AgentMessage),
            "reasoning" => Ok(Self::Reasoning),
            "function_call" => Ok(Self::FunctionCall),
            "code_interpreter_call" => Ok(Self::CodeInterpreterCall),
            "tool_search_call" => Ok(Self::ToolSearchCall),
            "tool_search_output" => Ok(Self::ToolSearchOutput),
            "custom_tool_call" => Ok(Self::CustomToolCall),
            "file_search_call" => Ok(Self::FileSearchCall),
            "web_search_call" => Ok(Self::WebSearchCall),
            "mcp_approval_request" => Ok(Self::McpApprovalRequest),
            "mcp_call" => Ok(Self::McpCall),
            "mcp_list_tools" => Ok(Self::McpListTools),
            "shell_call" => Ok(Self::ShellCall),
            "computer_call" => Ok(Self::ComputerCall),
            "compaction" => Ok(Self::Compaction),
            "message" => Ok(Self::Message),
            _ => Err(()),
        }
    }
}

impl TryFrom<&OutputItem> for SSEItemType {
    type Error = ();

    fn try_from(item: &OutputItem) -> Result<Self, Self::Error> {
        match item {
            OutputItem::Message(_) => Ok(Self::Message),
            OutputItem::FunctionCall(_) => Ok(Self::FunctionCall),
            OutputItem::CodeInterpreterCall(_) => Ok(Self::CodeInterpreterCall),
            OutputItem::ToolSearchCall(_) => Ok(Self::ToolSearchCall),
            OutputItem::ToolSearchOutput(_) => Ok(Self::ToolSearchOutput),
            OutputItem::CustomToolCall(_) => Ok(Self::CustomToolCall),
            OutputItem::FileSearchCall(_) => Ok(Self::FileSearchCall),
            OutputItem::WebSearchCall(_) => Ok(Self::WebSearchCall),
            OutputItem::McpApprovalRequest(_) => Ok(Self::McpApprovalRequest),
            OutputItem::McpCall(_) => Ok(Self::McpCall),
            OutputItem::McpListTools(_) => Ok(Self::McpListTools),
            OutputItem::ShellCall(_) => Ok(Self::ShellCall),
            OutputItem::ComputerCall(_) => Ok(Self::ComputerCall),
            OutputItem::Reasoning(_) => Ok(Self::Reasoning),
            OutputItem::Compaction(_) => Ok(Self::Compaction),
            OutputItem::CreateSubagentCall(_) => Ok(Self::CreateSubagentCall),
            OutputItem::SendSubagentInputCall(_) => Ok(Self::SendSubagentInputCall),
            OutputItem::WaitForSubagentsCall(_) => Ok(Self::WaitForSubagentsCall),
            OutputItem::InterruptSubagentCall(_) => Ok(Self::InterruptSubagentCall),
            OutputItem::MultiAgentCall(_) => Ok(Self::MultiAgentCall),
            OutputItem::MultiAgentCallOutput(_) => Ok(Self::MultiAgentCallOutput),
            OutputItem::AgentMessage(_) => Ok(Self::AgentMessage),
            OutputItem::Unknown => Err(()),
        }
    }
}

impl From<String> for SSEItemType {
    fn from(s: String) -> Self {
        Self::from(s.as_str())
    }
}

impl PartialEq<str> for SSEItemType {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for SSEItemType {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}
