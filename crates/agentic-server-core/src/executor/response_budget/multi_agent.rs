//! Retained-size accounting for shared collaboration and Sessions coordination items.

use super::{RETAINED_CONTAINER_OVERHEAD_BYTES, RetainedSize, sum_retained};
use crate::types::io::{
    AgentMessage, AgentMessageContent, AgentSessionCall, CreateSubagent, InterruptSubagent, MultiAgentCall,
    MultiAgentCallOutput, MultiAgentCallOutputContent, SendSubagentInput, WaitForSubagents,
};

impl RetainedSize for MultiAgentCall {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.id.len()
            + self.call_id.len()
            + self.arguments.len()
            + self.agent.retained_bytes()
    }
}

impl RetainedSize for MultiAgentCallOutputContent {
    fn retained_bytes(&self) -> usize {
        match self {
            Self::OutputText(part) => part.retained_bytes(),
        }
    }
}

impl RetainedSize for MultiAgentCallOutput {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.id.len()
            + self.call_id.len()
            + sum_retained(&self.output)
            + self.agent.retained_bytes()
    }
}

impl RetainedSize for AgentMessageContent {
    fn retained_bytes(&self) -> usize {
        match self {
            Self::InputText(part) | Self::Text(part) | Self::SummaryText(part) | Self::ReasoningText(part) => {
                part.retained_bytes()
            }
            Self::OutputText(part) => part.retained_bytes(),
            Self::InputImage(part) | Self::ComputerScreenshot(part) => part.retained_bytes(),
            Self::InputFile(part) => part.retained_bytes(),
            Self::Refusal(part) => part.retained_bytes(),
            Self::EncryptedContent { encrypted_content } => RETAINED_CONTAINER_OVERHEAD_BYTES + encrypted_content.len(),
        }
    }
}

impl RetainedSize for AgentMessage {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.id.len()
            + self.author.len()
            + self.recipient.len()
            + sum_retained(&self.content)
            + self.agent.retained_bytes()
    }
}

impl<T: RetainedSize> RetainedSize for AgentSessionCall<T> {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.id.len()
            + self.parameters.retained_bytes()
            + self.agent.retained_bytes()
    }
}

impl RetainedSize for CreateSubagent {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.agent_id.len()
            + self.model.as_ref().map_or(0, String::len)
            + self.reasoning_effort.as_ref().map_or(0, String::len)
            + sum_retained(&self.content)
    }
}

impl RetainedSize for SendSubagentInput {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.sender_agent_id.len()
            + self.recipient_agent_id.len()
            + sum_retained(&self.content)
    }
}

impl RetainedSize for WaitForSubagents {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.sender_agent_id.len()
            + self
                .recipient_agent_ids
                .iter()
                .map(|id| RETAINED_CONTAINER_OVERHEAD_BYTES + id.len())
                .sum::<usize>()
    }
}

impl RetainedSize for InterruptSubagent {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES + self.sender_agent_id.len() + self.recipient_agent_id.len()
    }
}
