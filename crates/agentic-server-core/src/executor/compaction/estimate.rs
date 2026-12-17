use std::borrow::{Borrow, Cow};

use crate::types::io::computer::{SCREENSHOT_NOT_RETAINED, ScreenshotWindow};
use crate::types::io::input::{SearchHistory, expand_carried_windows, is_search_item, model_items};
use crate::types::io::{
    CodeInterpreterCallOutput, InputContent, InputFileContent, InputItem, InputMessageContent, ReasoningOutput,
    ReasoningStatus, ResponsesInput, ToolCallOutput, ToolOutputContent,
};
use crate::types::request_response::RequestPayload;
use crate::utils::common::serialize_to_value;

const ESTIMATED_BYTES_PER_TOKEN: u64 = 4;
const ESTIMATED_INPUT_OVERHEAD_TOKENS: u64 = 1;
const ESTIMATED_ITEM_OVERHEAD_TOKENS: u64 = 12;
const ESTIMATED_CONTENT_PART_OVERHEAD_TOKENS: u64 = 7;
const ESTIMATED_JSON_VALUE_OVERHEAD_TOKENS: u64 = 1;

/// Fixed model-agnostic allowance for one image, including its content-part framing.
///
/// Actual vision-token usage depends on the model, processor, image dimensions, and detail
/// setting. A conservative fixed budget avoids treating images as free without mistaking their
/// base64 transport encoding for model-visible text.
pub(super) const ESTIMATED_IMAGE_TOKENS: u64 = 1_024;

#[derive(Default)]
struct InputTokenEstimate {
    text_bytes: u64,
    fixed_tokens: u64,
}

impl InputTokenEstimate {
    fn add_text(&mut self, text: &str) {
        let bytes = u64::try_from(text.len()).unwrap_or(u64::MAX);
        self.text_bytes = self.text_bytes.saturating_add(bytes);
    }

    fn add_optional_text(&mut self, text: Option<&str>) {
        if let Some(text) = text {
            self.add_text(text);
        }
    }

    const fn add_tokens(&mut self, tokens: u64) {
        self.fixed_tokens = self.fixed_tokens.saturating_add(tokens);
    }

    fn add_json_value(&mut self, value: &serde_json::Value) {
        self.add_tokens(ESTIMATED_JSON_VALUE_OVERHEAD_TOKENS);
        match value {
            serde_json::Value::String(text) => self.add_text(text),
            serde_json::Value::Number(number) => self.add_text(&number.to_string()),
            serde_json::Value::Array(values) => {
                for value in values {
                    self.add_json_value(value);
                }
            }
            serde_json::Value::Object(values) => {
                for (key, value) in values {
                    self.add_text(key);
                    self.add_json_value(value);
                }
            }
            serde_json::Value::Null | serde_json::Value::Bool(_) => {}
        }
    }

    fn total_tokens(self) -> u64 {
        let text_tokens = self.text_bytes / ESTIMATED_BYTES_PER_TOKEN
            + u64::from(!self.text_bytes.is_multiple_of(ESTIMATED_BYTES_PER_TOKEN));
        self.fixed_tokens.saturating_add(text_tokens)
    }

    fn add_message_content(&mut self, content: &InputMessageContent) {
        match content {
            InputMessageContent::Text(text) => self.add_text(text),
            InputMessageContent::Parts(parts) => {
                for part in parts {
                    match part {
                        InputContent::InputText(text)
                        | InputContent::OutputText(text)
                        | InputContent::ReasoningText(text) => {
                            self.add_tokens(ESTIMATED_CONTENT_PART_OVERHEAD_TOKENS);
                            self.add_text(&text.text);
                        }
                        InputContent::Refusal(refusal) => {
                            self.add_tokens(ESTIMATED_CONTENT_PART_OVERHEAD_TOKENS);
                            self.add_text(&refusal.refusal);
                        }
                        InputContent::InputImage(_) => self.add_tokens(ESTIMATED_IMAGE_TOKENS),
                        InputContent::InputFile(file) => self.add_file_content(file),
                        InputContent::Unknown(_) => self.add_tokens(ESTIMATED_CONTENT_PART_OVERHEAD_TOKENS),
                    }
                }
            }
        }
    }

    fn add_file_content(&mut self, file: &InputFileContent) {
        self.add_tokens(ESTIMATED_CONTENT_PART_OVERHEAD_TOKENS);
        self.add_optional_text(file.file_data.as_deref());
        self.add_optional_text(file.file_id.as_deref());
        self.add_optional_text(file.file_url.as_deref());
        self.add_optional_text(file.filename.as_deref());
        self.add_optional_text(file.detail.as_deref());
    }

    fn add_tool_call_output(&mut self, output: &ToolCallOutput) {
        match output {
            ToolCallOutput::Text(text) => self.add_text(text),
            ToolCallOutput::Content(parts) => {
                for part in parts {
                    match part {
                        ToolOutputContent::InputText(text) => {
                            self.add_tokens(ESTIMATED_CONTENT_PART_OVERHEAD_TOKENS);
                            self.add_text(&text.text);
                        }
                        ToolOutputContent::InputImage(_) => self.add_tokens(ESTIMATED_IMAGE_TOKENS),
                        ToolOutputContent::InputFile(file) => self.add_file_content(file),
                    }
                }
            }
        }
    }

    /// Adds an item; `outdated` when it is a screenshot the model is no longer sent.
    fn add_item(&mut self, item: &InputItem, outdated: bool) {
        if !item.is_model_visible() {
            return;
        }
        self.add_tokens(ESTIMATED_ITEM_OVERHEAD_TOKENS);

        match item {
            InputItem::Message(message) => {
                self.add_optional_text(message.id.as_deref());
                self.add_text(&message.role);
                self.add_message_content(&message.content);
            }
            InputItem::FunctionCall(call) => {
                self.add_optional_text(call.id.as_deref());
                self.add_text(&call.call_id);
                self.add_text(&call.name);
                self.add_optional_text(call.namespace.as_deref());
                self.add_text(&call.arguments);
            }
            InputItem::FunctionCallOutput(output) => {
                self.add_text(&output.call_id);
                self.add_tool_call_output(&output.output);
            }
            InputItem::CodeInterpreterCall(call) => {
                self.add_text(&call.id);
                self.add_text(&call.container_id);
                self.add_text(&call.code);
                if let Some(outputs) = &call.outputs {
                    for output in outputs {
                        match output {
                            CodeInterpreterCallOutput::Logs { logs } => self.add_text(logs),
                            CodeInterpreterCallOutput::Image { .. } => self.add_tokens(ESTIMATED_IMAGE_TOKENS),
                        }
                    }
                }
            }
            InputItem::CustomToolCall(call) => {
                self.add_text(&call.id);
                self.add_text(&call.call_id);
                self.add_text(&call.name);
                self.add_text(&call.input);
            }
            InputItem::CustomToolCallOutput(output) => {
                self.add_text(&output.call_id);
                self.add_optional_text(output.name.as_deref());
                self.add_tool_call_output(&output.output);
            }
            // A screenshot is estimated like any image input, not by its data URL length; one with no image reaches
            // the model as a short note.
            InputItem::ComputerCallOutput(output) if output.has_screenshot_source() && !outdated => {
                self.add_tokens(ESTIMATED_IMAGE_TOKENS);
            }
            InputItem::ComputerCallOutput(output) => {
                self.add_text(&output.call_id);
                self.add_text(SCREENSHOT_NOT_RETAINED);
            }
            InputItem::ComputerCall(_) | InputItem::ShellCall(_) | InputItem::ShellCallOutput(_) => {
                // Shell and computer call items carry textual commands or actions, without image payloads.
                match serialize_to_value(item) {
                    Ok(value) => self.add_json_value(&value),
                    Err(_) => self.add_tokens(u64::MAX),
                }
            }
            InputItem::Reasoning(reasoning) => self.add_reasoning(reasoning),
            InputItem::WebSearchCall(call) => {
                self.add_text(&call.id);
                if let Ok(action) = serialize_to_value(&call.action) {
                    self.add_json_value(&action);
                }
            }
            InputItem::FileSearchCall(call) => {
                self.add_text(&call.id);
                for query in &call.queries {
                    self.add_text(query);
                }
                if let Some(results) = &call.results
                    && let Ok(results) = serialize_to_value(results)
                {
                    self.add_json_value(&results);
                }
            }
            InputItem::McpCall(call) => {
                self.add_text(&call.id);
                self.add_text(&call.server_label);
                self.add_text(&call.name);
                self.add_text(&call.arguments);
                self.add_optional_text(call.output.as_deref());
            }
            InputItem::Compaction(compaction) => {
                // `model_input` presents the checkpoint as one assistant output-text message.
                self.add_text("assistant");
                self.add_tokens(ESTIMATED_CONTENT_PART_OVERHEAD_TOKENS);
                self.add_text(&compaction.encrypted_content);
            }
            // `from_items` counts a search item as the function call or output the model reads.
            InputItem::ToolSearchCall(_)
            | InputItem::ToolSearchOutput(_)
            | InputItem::MultiAgentCall(_)
            | InputItem::MultiAgentCallOutput(_)
            | InputItem::AgentMessage(_)
            | InputItem::McpListTools(_)
            | InputItem::CompactionTrigger => {}
        }
    }

    fn add_reasoning(&mut self, reasoning: &ReasoningOutput) {
        self.add_text(&reasoning.id);
        self.add_optional_text(reasoning.status.map(ReasoningStatus::as_str));
        for content in &reasoning.content {
            self.add_tokens(ESTIMATED_CONTENT_PART_OVERHEAD_TOKENS);
            self.add_text(&content.text);
        }
        for summary in &reasoning.summary {
            // Match the previous JSON estimate: one object, two strings,
            // and the literal field names, without reconstructing JSON.
            self.add_tokens(3 * ESTIMATED_JSON_VALUE_OVERHEAD_TOKENS);
            self.add_text("type");
            self.add_text("summary_text");
            self.add_text("text");
            self.add_text(&summary.text);
        }
        if let Some(encrypted_content) = &reasoning.encrypted_content {
            self.add_tokens(ESTIMATED_JSON_VALUE_OVERHEAD_TOKENS);
            self.add_text(encrypted_content.as_str());
        }
    }
}

/// Estimate the current model-facing context size without requiring a model-specific tokenizer.
///
/// Textual fields are aggregated at four UTF-8 bytes per token, with fixed allowances for
/// Responses framing. Images receive [`ESTIMATED_IMAGE_TOKENS`] each; their URLs and inline bytes
/// are deliberately excluded because vision-token usage is unrelated to base64 transport size.
#[must_use]
pub(crate) fn estimate_input_tokens(input: &ResponsesInput) -> u64 {
    match input {
        ResponsesInput::Text(text) => {
            let mut estimate = InputTokenEstimate::default();
            estimate.add_tokens(ESTIMATED_INPUT_OVERHEAD_TOKENS);
            estimate.add_text(text);
            estimate.total_tokens()
        }
        ResponsesInput::Items(_) => estimate_items(input.input_items()),
    }
}

pub(crate) fn estimate_history_tokens(items: &[InputItem]) -> u64 {
    estimate_items(items.iter().map(Cow::Borrowed))
}

/// Estimates items as the model reads them: a compaction that carries its window counts as that window.
fn estimate_items<'a>(items: impl IntoIterator<Item = Cow<'a, InputItem>>) -> u64 {
    InputTokenEstimate::from_items(expand_carried_windows(items), None).total_tokens()
}

/// [`estimate_input_tokens`] for a request's input as its model reads it: outdated screenshots count as the note that
/// replaces them.
pub(crate) fn estimate_request_tokens(request: &RequestPayload) -> u64 {
    match &request.input {
        ResponsesInput::Text(_) => estimate_input_tokens(&request.input),
        ResponsesInput::Items(_) => InputTokenEstimate::from_items(
            expand_carried_windows(request.input.input_items()),
            Some(request.declares_server_computer()),
        )
        .total_tokens(),
    }
}

impl InputTokenEstimate {
    /// Estimates what the model reads: a search item counts as the function call or output it is lowered to.
    /// `window` is `Some(server_computer)` to count each outdated screenshot as its note (see [`ScreenshotWindow`]).
    fn from_items<T: Borrow<InputItem>>(items: Vec<T>, window: Option<bool>) -> Self {
        let mut estimate = Self::default();
        estimate.add_tokens(ESTIMATED_INPUT_OVERHEAD_TOKENS);
        let items: Vec<T> = model_items(items).collect();
        let search_history = SearchHistory::scan(&items);
        let mut window = window.map_or_else(ScreenshotWindow::default, |server_computer| {
            ScreenshotWindow::over(items.iter().map(Borrow::borrow), server_computer)
        });
        for (position, item) in items.iter().enumerate() {
            let item = item.borrow();
            let outdated = window.outdated(item);
            if is_search_item(item) {
                if let Some(lowered) = search_history.lowered(position, item) {
                    estimate.add_item(&lowered, false);
                }
            } else {
                estimate.add_item(item, outdated);
            }
        }
        estimate
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::multi_agent::CompactionPlan;
    use crate::types::agent::AgentIdentity;
    use crate::types::io::{CompactionItem, InputMessage, InputMessageContent};
    use crate::types::request_response::RequestPayload;

    fn user_message(text: &str) -> InputItem {
        InputItem::Message(InputMessage {
            role: "user".to_owned(),
            content: InputMessageContent::Text(text.to_owned()),
            ..Default::default()
        })
    }

    /// A subagent counts a carried compaction window as the model reads it, as single-agent automatic compaction
    /// does, so both compact at the same threshold.
    #[test]
    fn multi_agent_compaction_counts_a_carried_window_like_single_agent() {
        let carrying = CompactionItem::carrying(
            Some("cmp_1".to_owned()),
            "summary".to_owned(),
            vec![user_message(&"kept ".repeat(200))],
        )
        .unwrap();
        let history = vec![InputItem::Compaction(carrying), user_message("next")];
        let single_agent = estimate_input_tokens(&ResponsesInput::from(history.clone()));
        for (threshold, compacts) in [(single_agent, false), (single_agent - 1, true)] {
            let mut request = RequestPayload::default();
            request.set_default_compact_threshold(threshold);
            let plan = CompactionPlan::prepare(&AgentIdentity::root(), 0, &history, &request).unwrap();
            assert_eq!(
                plan.is_some(),
                compacts,
                "threshold {threshold}, single-agent estimate {single_agent}"
            );
        }
    }
}
