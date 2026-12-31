//! Identify whether resolved input contains context worth compacting.

use crate::types::io::{InputContent, InputItem, InputMessageContent};

fn value_has_content(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::String(text) => !text.trim().is_empty(),
        serde_json::Value::Array(values) => values.iter().any(value_has_content),
        serde_json::Value::Object(values) => values.values().any(value_has_content),
        serde_json::Value::Bool(_) | serde_json::Value::Number(_) => true,
    }
}

pub(super) fn item_has_meaningful_context(item: &InputItem) -> bool {
    match item {
        InputItem::Message(message) => match &message.content {
            InputMessageContent::Text(text) => !text.trim().is_empty(),
            InputMessageContent::Parts(parts) => parts.iter().any(|part| match part {
                InputContent::InputText(text) | InputContent::OutputText(text) | InputContent::ReasoningText(text) => {
                    !text.text.trim().is_empty()
                }
                // An image is context whether it is inline or a file reference.
                InputContent::InputImage(image) => [image.image_url.as_deref(), image.file_id.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(|reference| !reference.trim().is_empty()),
                InputContent::Refusal(refusal) => !refusal.refusal.trim().is_empty(),
                // Validation accepts only inline text files, so the file data is the context.
                InputContent::InputFile(file) => file.file_data.as_deref().is_some_and(|data| !data.trim().is_empty()),
                // Unmodeled parts are rejected during typed input validation.
                InputContent::Unknown(_) => false,
            }),
        },
        InputItem::FunctionCall(call) => !call.name.trim().is_empty() || !call.arguments.trim().is_empty(),
        InputItem::CodeInterpreterCall(call) => {
            !call.code.trim().is_empty() || call.outputs.as_ref().is_some_and(|outputs| !outputs.is_empty())
        }
        InputItem::FunctionCallOutput(output) => output.output.has_content(),
        InputItem::ToolSearchCall(call) => call.call_id.is_some() || value_has_content(&call.arguments),
        InputItem::ToolSearchOutput(output) => output.call_id.is_some() || !output.tools.is_empty(),
        InputItem::CustomToolCall(call) => !call.name.trim().is_empty() || !call.input.trim().is_empty(),
        InputItem::CustomToolCallOutput(output) => output.output.has_content(),
        InputItem::ShellCall(call) => !call.action.commands.is_empty(),
        InputItem::ShellCallOutput(output) => !output.output.is_empty(),
        // A call is context even with an empty batch: the model asked to see the screen.
        InputItem::ComputerCall(_) => true,
        InputItem::ComputerCallOutput(output) => {
            let image = output.output.image();
            [image.image_url.as_deref(), image.file_id.as_deref()]
                .into_iter()
                .flatten()
                .any(|reference| !reference.trim().is_empty())
        }
        InputItem::Reasoning(reasoning) => {
            reasoning.content.iter().any(|content| !content.text.trim().is_empty())
                // Preserve the previous JSON policy: even an empty summary part
                // carried its nonempty `summary_text` discriminator.
                || !reasoning.summary.is_empty()
                || reasoning
                    .encrypted_content
                    .as_ref()
                    .is_some_and(|state| !state.as_str().trim().is_empty())
        }
        InputItem::Compaction(compaction) => !compaction.encrypted_content.trim().is_empty(),
        InputItem::CreateSubagentCall(_)
        | InputItem::SendSubagentInputCall(_)
        | InputItem::WaitForSubagentsCall(_)
        | InputItem::InterruptSubagentCall(_)
        | InputItem::MultiAgentCall(_)
        | InputItem::MultiAgentCallOutput(_)
        | InputItem::AgentMessage(_)
        | InputItem::McpListTools(_)
        | InputItem::McpApprovalRequest(_)
        | InputItem::McpApprovalResponse(_)
        | InputItem::ItemReference { .. }
        | InputItem::CompactionTrigger
        | InputItem::FileSearchCall(_)
        | InputItem::WebSearchCall(_)
        | InputItem::McpCall(_) => false,
    }
}
