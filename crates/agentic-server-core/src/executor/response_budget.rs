//! Retained-size accounting and the cumulative budget for one Responses request.
//!
//! Two owners share this module. [`ExecutorResponseBudget`] is the per-request
//! ceiling, charged by synchronous ingestion for retained output items and by
//! the gateway for tool outputs. [`RetainedSize`] is the single measurement of
//! the logical retained size of output items and steering input. Ingestion
//! charges growth incrementally and reconciles against this measurement at
//! completion, so a new variable-sized field is added in exactly one place.
mod annotation;
mod client_outputs;
mod computer;
mod file_search;
mod input;
mod reasoning;

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
#[cfg(test)]
use std::sync::atomic::Ordering;

use serde_json::Value;

use crate::executor::error::{ExecutorError, ExecutorResult, ResourceLimit};
use crate::types::file_search::AttributeValue;
use crate::types::io::output::{McpListTool, McpListTools, McpToolExecutionError};
use crate::types::io::{
    AgentAttribution, AgentMessage, AgentMessageContent, CodeInterpreterCall, CodeInterpreterCallOutput,
    CompactionItem, CustomToolCall, FileSearchCall, FileSearchCallResult, FunctionToolCall, McpCall, McpCallError,
    MultiAgentCall, MultiAgentCallOutput, MultiAgentCallOutputContent, OutputItem, OutputMessage, OutputMessageContent,
    OutputTextContent, OutputTextLogprob, ShellCall, ToolSearchCall, TopLogprob, WebSearchAction, WebSearchCall,
};
use crate::types::request_response::IncompleteDetails;
#[cfg(test)]
use crate::types::request_response::ResponsePayload;
use crate::utils::common::try_add_within;

/// Fixed charge for every retained container: an input message, output item, content part,
/// a shell command, a JSON array or object. It bounds structural growth that
/// carries no text, such as an empty content part.
pub(super) const RETAINED_CONTAINER_OVERHEAD_BYTES: usize = 32;

#[derive(Clone, Debug)]
pub(super) struct ExecutorResponseBudget {
    limit: usize,
    used: Arc<AtomicUsize>,
}

impl ExecutorResponseBudget {
    pub(super) fn with_limit(limit: usize) -> Self {
        Self {
            limit,
            used: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[cfg(test)]
    pub(super) fn used(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }

    pub(super) fn consume(&self, bytes: usize) -> ExecutorResult<()> {
        if try_add_within(&self.used, bytes, self.limit) {
            Ok(())
        } else {
            Err(ExecutorError::ResourceLimitExceeded {
                limit: ResourceLimit::ResponseBudget,
                max_bytes: self.limit,
            })
        }
    }
}

/// Bytes accounted so far for one retained slot, and the only way to change them.
///
/// Every lifecycle operation uses one of three moves:
/// - [`charge`](Self::charge) for growth known before it happens (a delta, a new
///   container), checked against the budget before the state grows;
/// - [`grow`](Self::grow) for a mutation whose retained growth is only known by
///   measuring the affected state before and after, so accounting observes the
///   same completion policy that mutates the item instead of re-deriving it;
/// - [`reconcile`](Self::reconcile) for a comprehensive measurement of the
///   completed item, charging only what incremental accounting has not yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct RetainedAccount {
    accounted: usize,
}

impl RetainedAccount {
    #[cfg(test)]
    pub(super) fn accounted(self) -> usize {
        self.accounted
    }

    /// Charge growth that is known before the retained state grows.
    pub(super) fn charge(&mut self, budget: Option<&ExecutorResponseBudget>, bytes: usize) -> ExecutorResult<()> {
        if bytes == 0 {
            return Ok(());
        }
        if let Some(budget) = budget {
            budget.consume(bytes)?;
        }
        self.accounted = self.accounted.saturating_add(bytes);
        Ok(())
    }

    /// Apply `mutate` and charge the measured growth of `state`.
    ///
    /// `measure` must cover every field `mutate` can grow; measuring a superset
    /// is harmless. A rejected charge fails the round, so the state that grew
    /// past the budget is dropped with it and the overshoot is bounded by the
    /// single payload that caused it.
    pub(super) fn grow<T>(
        &mut self,
        budget: Option<&ExecutorResponseBudget>,
        state: &mut T,
        measure: impl Fn(&T) -> usize,
        mutate: impl FnOnce(&mut T),
    ) -> ExecutorResult<()> {
        let before = measure(state);
        mutate(state);
        let after = measure(state);
        self.charge(budget, after.saturating_sub(before))
    }

    /// Bring the account up to a comprehensive measurement of the retained item.
    ///
    /// Incremental accounting may exceed the measurement (a discarded empty
    /// part, a streamed buffer superseded by its completion); it never refunds.
    pub(super) fn reconcile(&mut self, budget: Option<&ExecutorResponseBudget>, measured: usize) -> ExecutorResult<()> {
        self.charge(budget, measured.saturating_sub(self.accounted))
    }
}

/// Bytes an item keeps in executor memory once retained.
///
/// Counts every variable-sized field (identifiers, text, arguments, nested
/// JSON) plus [`RETAINED_CONTAINER_OVERHEAD_BYTES`] per container or JSON value.
/// Only fields represented by bounded enums are excluded. String-valued types,
/// roles, and statuses are measured even when their usual vocabulary is fixed.
pub(in crate::executor) trait RetainedSize {
    fn retained_bytes(&self) -> usize;
}

fn opt_len(value: Option<&String>) -> usize {
    value.map_or(0, String::len)
}

fn sum_retained<'a, T: RetainedSize + 'a>(items: impl IntoIterator<Item = &'a T>) -> usize {
    items.into_iter().map(RetainedSize::retained_bytes).sum()
}

impl RetainedSize for Value {
    /// Approximates the serialized footprint of arbitrary JSON without serializing it.
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + match self {
                Value::Null => 4,
                Value::Bool(_) => 5,
                Value::Number(_) => 8,
                Value::String(text) => text.len(),
                Value::Array(items) => sum_retained(items),
                Value::Object(map) => map
                    .iter()
                    .map(|(key, value)| key.len() + value.retained_bytes())
                    .sum::<usize>(),
            }
    }
}

impl<T: RetainedSize> RetainedSize for Option<T> {
    fn retained_bytes(&self) -> usize {
        self.as_ref().map_or(0, RetainedSize::retained_bytes)
    }
}

impl RetainedSize for IncompleteDetails {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES + opt_len(self.reason.as_ref())
    }
}

impl RetainedSize for OutputTextContent {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + "output_text".len()
            + self.text.len()
            + self.annotations.as_ref().map_or(0, sum_retained)
            + sum_retained(&self.logprobs)
    }
}

impl RetainedSize for OutputMessage {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.agent.retained_bytes()
            + self.id.len()
            + self.role.len()
            + sum_retained(&self.content)
    }
}

impl RetainedSize for FunctionToolCall {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.agent.retained_bytes()
            + self.id.len()
            + self.call_id.len()
            + self.name.len()
            + opt_len(self.namespace.as_ref())
            + self.arguments.len()
    }
}

impl RetainedSize for CustomToolCall {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.agent.retained_bytes()
            + self.id.len()
            + self.call_id.len()
            + self.name.len()
            + self.input.len()
    }
}

impl RetainedSize for CodeInterpreterCallOutput {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + match self {
                Self::Logs { logs } => logs.len(),
                Self::Image { url } => url.len(),
            }
    }
}

impl RetainedSize for CodeInterpreterCall {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.agent.retained_bytes()
            + self.id.len()
            + self.container_id.len()
            + self.code.len()
            + self
                .outputs
                .as_ref()
                .map_or(0, |outputs| RETAINED_CONTAINER_OVERHEAD_BYTES + sum_retained(outputs))
    }
}

impl RetainedSize for ShellCall {
    fn retained_bytes(&self) -> usize {
        let commands = self
            .action
            .commands
            .iter()
            .map(|command| RETAINED_CONTAINER_OVERHEAD_BYTES + command.len())
            .sum::<usize>();
        let extras = self
            .extra
            .iter()
            .chain(self.action.extra.iter())
            .map(|(key, value)| key.len() + value.retained_bytes())
            .sum::<usize>();
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.agent.retained_bytes()
            + opt_len(self.id.as_ref())
            + self.call_id.len()
            + commands
            + extras
    }
}

impl RetainedSize for ToolSearchCall {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.agent.retained_bytes()
            + self.id.len()
            + opt_len(self.call_id.as_ref())
            + self.arguments.retained_bytes()
    }
}

impl RetainedSize for WebSearchAction {
    fn retained_bytes(&self) -> usize {
        match self {
            Self::Search(search) => {
                search.type_.len()
                    + search.query.len()
                    + search
                        .queries
                        .iter()
                        .map(|query| RETAINED_CONTAINER_OVERHEAD_BYTES + query.len())
                        .sum::<usize>()
                    + search
                        .sources
                        .iter()
                        .map(|source| {
                            RETAINED_CONTAINER_OVERHEAD_BYTES + source.url.len() + opt_len(source.title.as_ref())
                        })
                        .sum::<usize>()
            }
            Self::OpenPage(open) => opt_len(open.url.as_ref()),
            Self::FindInPage(find) => find.pattern.len() + find.url.len(),
        }
    }
}

impl RetainedSize for WebSearchCall {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES + self.agent.retained_bytes() + self.id.len() + self.action.retained_bytes()
    }
}

impl RetainedSize for McpToolExecutionError {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.type_.len()
            + self
                .content
                .iter()
                .map(|content| {
                    RETAINED_CONTAINER_OVERHEAD_BYTES
                        + content.type_.len()
                        + content.text.len()
                        + content.annotations.retained_bytes()
                        + content.meta.retained_bytes()
                })
                .sum::<usize>()
    }
}

impl RetainedSize for McpCallError {
    fn retained_bytes(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::ToolExecution(error) => error.retained_bytes(),
            Self::Unknown(value) => value.retained_bytes(),
        }
    }
}

impl RetainedSize for McpCall {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.agent.retained_bytes()
            + self.id.len()
            + self.server_label.len()
            + self.name.len()
            + self.arguments.len()
            + opt_len(self.approval_request_id.as_ref())
            + opt_len(self.output.as_ref())
            + self.error.retained_bytes()
    }
}

impl RetainedSize for McpListTool {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.name.len()
            + opt_len(self.description.as_ref())
            + self.input_schema.retained_bytes()
            + self.annotations.retained_bytes()
    }
}

impl RetainedSize for McpListTools {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.agent.retained_bytes()
            + self.id.len()
            + self.server_label.len()
            + opt_len(self.error.as_ref())
            + sum_retained(&self.tools)
    }
}

impl RetainedSize for CompactionItem {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.agent.retained_bytes()
            + opt_len(self.id.as_ref())
            + self.encrypted_content.len()
    }
}

impl RetainedSize for AgentAttribution {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES + self.agent_name.len()
    }
}

impl RetainedSize for OutputMessageContent {
    fn retained_bytes(&self) -> usize {
        match self {
            Self::InputText(part) => "input_text".len() + part.retained_bytes(),
            Self::OutputText(part) => part.retained_bytes(),
        }
    }
}

impl RetainedSize for TopLogprob {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES + self.token.len() + self.bytes.len()
    }
}

impl RetainedSize for OutputTextLogprob {
    fn retained_bytes(&self) -> usize {
        RETAINED_CONTAINER_OVERHEAD_BYTES + self.token.len() + self.bytes.len() + sum_retained(&self.top_logprobs)
    }
}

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

impl RetainedSize for OutputItem {
    fn retained_bytes(&self) -> usize {
        match self {
            Self::Message(item) => item.retained_bytes(),
            Self::FunctionCall(item) => item.retained_bytes(),
            Self::CodeInterpreterCall(item) => item.retained_bytes(),
            Self::CustomToolCall(item) => item.retained_bytes(),
            Self::ShellCall(item) => item.retained_bytes(),
            Self::ComputerCall(item) => item.retained_bytes(),
            Self::ComputerCallOutput(item) => item.retained_bytes(),
            Self::Reasoning(item) => item.retained_bytes(),
            Self::ToolSearchCall(item) => item.retained_bytes(),
            Self::FileSearchCall(item) => item.retained_bytes(),
            Self::ToolSearchOutput(item) => item.retained_bytes(),
            Self::WebSearchCall(item) => item.retained_bytes(),
            Self::McpCall(item) => item.retained_bytes(),
            Self::McpListTools(item) => item.retained_bytes(),
            Self::Compaction(item) => item.retained_bytes(),
            Self::MultiAgentCall(item) => item.retained_bytes(),
            Self::MultiAgentCallOutput(item) => item.retained_bytes(),
            Self::AgentMessage(item) => item.retained_bytes(),
            Self::Unknown => RETAINED_CONTAINER_OVERHEAD_BYTES,
        }
    }
}

pub(in crate::executor) fn retained_response_parts_bytes(
    response_id: &str,
    output: &[OutputItem],
    service_tier: Option<&str>,
    incomplete_details: Option<&IncompleteDetails>,
    error: Option<&Value>,
) -> usize {
    RETAINED_CONTAINER_OVERHEAD_BYTES
        + response_id.len()
        + sum_retained(output)
        + service_tier.map_or(0, |tier| RETAINED_CONTAINER_OVERHEAD_BYTES + tier.len())
        + incomplete_details.map_or(0, RetainedSize::retained_bytes)
        + error.map_or(0, RetainedSize::retained_bytes)
}

#[cfg(test)]
pub(in crate::executor) fn retained_response_bytes(response: &ResponsePayload) -> usize {
    retained_response_parts_bytes(
        &response.id,
        &response.output,
        response.service_tier.as_deref(),
        response.incomplete_details.as_ref(),
        response.error.as_ref(),
    )
}

#[cfg(test)]
pub(super) mod test_support;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::io::output::{
        McpListTool, McpListTools, ReasoningOutput, ReasoningTextContent, WebSearchActionOpenPage,
        WebSearchActionSearch, WebSearchCall, WebSearchCallStatus,
    };
    use crate::types::io::{
        CodeInterpreterCallStatus, InputTextContent, McpCall, McpCallStatus, OpaqueReasoning, ToolOutputContent,
    };
    use crate::types::io::{InputContent, InputItem, InputMessage, InputMessageContent, ResponsesInput};
    use crate::types::websocket::SteeringInput;
    use crate::utils::common::deserialize_from_value;

    fn steering_message(content: InputMessageContent) -> SteeringInput {
        SteeringInput::try_from(ResponsesInput::from(vec![InputItem::Message(InputMessage {
            role: "user".to_owned(),
            content,
            ..InputMessage::default()
        })]))
        .unwrap()
    }

    #[test]
    fn steering_text_counts_utf8_bytes_and_empty_input() {
        let empty = SteeringInput::try_from(ResponsesInput::Text(String::new())).unwrap();
        let text = "é🙂".repeat(256);
        let expected_growth = text.len();
        let input = SteeringInput::try_from(ResponsesInput::Text(text)).unwrap();
        assert_eq!(empty.retained_bytes(), RETAINED_CONTAINER_OVERHEAD_BYTES);
        assert_eq!(input.retained_bytes() - empty.retained_bytes(), expected_growth);
    }

    #[test]
    fn steering_media_reuses_tool_output_sizes_and_counts_every_field() {
        for (wire, fields) in [
            (serde_json::json!({"type":"input_text", "text":""}), &["text"][..]),
            (
                serde_json::json!({"type":"input_image", "file_id":"", "image_url":"", "detail":""}),
                &["file_id", "image_url", "detail"][..],
            ),
            (
                serde_json::json!({"type":"input_file", "file_data":"", "file_id":"", "file_url":"",
                    "filename":"", "detail":""}),
                &["file_data", "file_id", "file_url", "filename", "detail"][..],
            ),
        ] {
            let input_part: InputContent = deserialize_from_value(wire.clone()).unwrap();
            let tool_part: ToolOutputContent = deserialize_from_value(wire.clone()).unwrap();
            assert_eq!(input_part.retained_bytes(), tool_part.retained_bytes());
            let small = steering_message(InputMessageContent::Parts(vec![input_part]));
            for field in fields {
                let mut larger_wire = wire.clone();
                larger_wire[field] = Value::String("x".repeat(1024));
                let input_part = deserialize_from_value(larger_wire).unwrap();
                let large = steering_message(InputMessageContent::Parts(vec![input_part]));
                assert_eq!(large.retained_bytes() - small.retained_bytes(), 1024, "field: {field}");
            }
        }
    }

    #[test]
    fn steering_nested_extensions_cannot_bypass_the_measured_budget() {
        for mut wire in [
            serde_json::json!({"type":"input_text", "text":""}),
            serde_json::json!({"type":"input_image", "image_url":""}),
            serde_json::json!({"type":"input_file", "file_data":""}),
        ] {
            wire["extension"] = serde_json::json!({"nested":[{"payload":""}]});
            let part = deserialize_from_value(wire.clone()).unwrap();
            let small = steering_message(InputMessageContent::Parts(vec![part]));
            wire["extension"]["nested"][0]["payload"] = Value::String("x".repeat(4096));
            let part = deserialize_from_value(wire).unwrap();
            let large = steering_message(InputMessageContent::Parts(vec![part]));
            assert_eq!(large.retained_bytes() - small.retained_bytes(), 4096);
            let budget = ExecutorResponseBudget::with_limit(small.retained_bytes());
            assert!(matches!(
                budget.consume(large.retained_bytes()),
                Err(ExecutorError::ResourceLimitExceeded {
                    limit: ResourceLimit::ResponseBudget,
                    ..
                })
            ));
            assert_eq!(budget.used(), 0);
        }
    }

    #[test]
    fn steering_empty_messages_and_parts_still_consume_retained_capacity() {
        let message = InputItem::Message(InputMessage {
            role: "user".to_owned(),
            content: InputMessageContent::Text(String::new()),
            ..InputMessage::default()
        });
        let one = SteeringInput::try_from(ResponsesInput::from(vec![message.clone()])).unwrap();
        let many = SteeringInput::try_from(ResponsesInput::from(vec![message; 128])).unwrap();
        assert!(one.retained_bytes() > RETAINED_CONTAINER_OVERHEAD_BYTES);
        assert!(many.retained_bytes() - one.retained_bytes() >= 127 * RETAINED_CONTAINER_OVERHEAD_BYTES);

        let empty_parts = steering_message(InputMessageContent::Parts(Vec::new()));
        let many_parts = steering_message(InputMessageContent::Parts(
            (0..128)
                .map(|_| InputContent::InputText(InputTextContent::new("")))
                .collect(),
        ));
        assert!(many_parts.retained_bytes() - empty_parts.retained_bytes() >= 128 * RETAINED_CONTAINER_OVERHEAD_BYTES);
    }

    #[test]
    fn retained_accounting_for_code_interpreter_call_and_outputs() {
        let call = OutputItem::CodeInterpreterCall(CodeInterpreterCall {
            agent: None,
            id: "ci_1".to_owned(),
            container_id: "cntr_1".to_owned(),
            code: "print(42)".to_owned(),
            status: CodeInterpreterCallStatus::Completed,
            outputs: Some(vec![
                CodeInterpreterCallOutput::logs("42\n".to_owned()),
                CodeInterpreterCallOutput::Image {
                    url: "https://example.test/plot.png".to_owned(),
                },
            ]),
        });

        assert_eq!(
            call.retained_bytes(),
            RETAINED_CONTAINER_OVERHEAD_BYTES * 4
                + "ci_1".len()
                + "cntr_1".len()
                + "print(42)".len()
                + "42\n".len()
                + "https://example.test/plot.png".len()
        );
    }

    #[test]
    fn agent_message_parts_charge_media_text_and_extension_fields() {
        for (mut wire, field) in [
            (serde_json::json!({"type":"input_text","text":""}), "text"),
            (serde_json::json!({"type":"output_text","text":""}), "text"),
            (serde_json::json!({"type":"text","text":""}), "text"),
            (serde_json::json!({"type":"summary_text","text":""}), "text"),
            (serde_json::json!({"type":"reasoning_text","text":""}), "text"),
            (serde_json::json!({"type":"input_image","image_url":""}), "image_url"),
            (
                serde_json::json!({"type":"computer_screenshot","image_url":""}),
                "image_url",
            ),
            (serde_json::json!({"type":"input_file","file_data":""}), "file_data"),
            (serde_json::json!({"type":"refusal","refusal":""}), "refusal"),
            (
                serde_json::json!({"type":"encrypted_content","encrypted_content":""}),
                "encrypted_content",
            ),
        ] {
            let small: AgentMessageContent = serde_json::from_value(wire.clone()).unwrap();
            wire[field] = serde_json::json!("x".repeat(1024));
            let large: AgentMessageContent = serde_json::from_value(wire).unwrap();
            assert_eq!(large.retained_bytes() - small.retained_bytes(), 1024);
            assert!(small.retained_bytes() >= RETAINED_CONTAINER_OVERHEAD_BYTES);
        }
        let empty: AgentMessageContent = serde_json::from_value(serde_json::json!({
            "type":"computer_screenshot","detail":"high"}))
        .unwrap();
        let extended: AgentMessageContent = serde_json::from_value(serde_json::json!({
            "type":"computer_screenshot","detail":"high","extension":"x".repeat(1024)}))
        .unwrap();
        assert!(extended.retained_bytes() >= empty.retained_bytes() + 1024);
    }

    #[test]
    fn attribution_collaboration_and_logprobs_are_charged() {
        let mut message = OutputMessage::new("msg_test", crate::types::event::MessageStatus::Completed);
        let base = message.retained_bytes();
        message.agent = Some(AgentAttribution {
            agent_name: "/root/review".into(),
        });
        assert_eq!(
            message.retained_bytes() - base,
            RETAINED_CONTAINER_OVERHEAD_BYTES + "/root/review".len()
        );
        let mut part = OutputTextContent::new("OK");
        let base = part.retained_bytes();
        part.logprobs = vec![OutputTextLogprob {
            token: "OK".into(),
            bytes: vec![79, 75],
            logprob: -0.5,
            top_logprobs: vec![TopLogprob {
                token: "NO".into(),
                bytes: vec![78, 79],
                logprob: -1.5,
            }],
        }];
        assert_eq!(part.retained_bytes() - base, 2 * RETAINED_CONTAINER_OVERHEAD_BYTES + 8);
        let opaque = "x".repeat(1024);
        for wire in [
            serde_json::json!({"type": "multi_agent_call", "id": "mac_1", "call_id": "call_1",
                "action": "send_message", "arguments": opaque}),
            serde_json::json!({"type": "multi_agent_call_output", "id": "maco_1", "call_id": "call_1",
                "action": "list_agents", "output": [{"type": "output_text", "text": opaque}]}),
            serde_json::json!({"type": "agent_message", "id": "amsg_1", "author": "/root/review",
                "recipient": "/root", "content": [{"type": "encrypted_content", "encrypted_content": opaque}]}),
        ] {
            let item: OutputItem = serde_json::from_value(wire).unwrap();
            let bytes = item.retained_bytes();
            assert!(bytes > opaque.len());
            let budget = ExecutorResponseBudget::with_limit(bytes - 1);
            assert!(RetainedAccount::default().reconcile(Some(&budget), bytes).is_err());
        }
    }

    #[test]
    fn retained_response_bytes_accounts_for_id_and_items() {
        let mut payload = ResponsePayload {
            id: "resp_test".to_owned(),
            object: "response".to_owned(),
            created_at: 1000,
            model: "test".to_owned(),
            status: "completed".to_owned(),
            output: vec![OutputItem::Unknown],
            usage: None,
            incomplete_details: None,
            error: None,
            previous_response_id: None,
            conversation: None,
            instructions: None,
            max_tool_calls: None,
            service_tier: None,
            tools: None,
            tool_choice: None,
            standard_fields: crate::types::request_response::StandardResponseFields::default(),
        };
        let expected = RETAINED_CONTAINER_OVERHEAD_BYTES + "resp_test".len() + RETAINED_CONTAINER_OVERHEAD_BYTES;
        assert_eq!(retained_response_bytes(&payload), expected);
        assert_eq!(
            retained_response_parts_bytes(&payload.id, &payload.output, None, None, None),
            expected
        );

        payload.service_tier = Some("priority".to_owned());
        let expected_with_tier = expected + RETAINED_CONTAINER_OVERHEAD_BYTES + "priority".len();
        assert_eq!(retained_response_bytes(&payload), expected_with_tier);
    }

    #[test]
    fn retained_accounting_for_web_search_mcp_and_reasoning() {
        let ws_search = OutputItem::WebSearchCall(WebSearchCall {
            agent: None,
            id: "ws_1".to_owned(),
            status: WebSearchCallStatus::Completed,
            action: WebSearchAction::Search(
                WebSearchActionSearch::try_new(vec!["query1".to_owned(), "q2".to_owned()], vec![]).unwrap(),
            ),
        });
        // `query` mirrors the first entry of `queries` and is retained separately.
        assert_eq!(
            ws_search.retained_bytes(),
            RETAINED_CONTAINER_OVERHEAD_BYTES * 3
                + "search".len()
                + "ws_1".len()
                + "query1".len()
                + ("query1".len() + "q2".len())
        );

        let ws_open = OutputItem::WebSearchCall(WebSearchCall {
            agent: None,
            id: "ws_2".to_owned(),
            status: WebSearchCallStatus::Completed,
            action: WebSearchAction::OpenPage(WebSearchActionOpenPage {
                url: Some("https://example.com".to_owned()),
            }),
        });
        assert_eq!(
            ws_open.retained_bytes(),
            RETAINED_CONTAINER_OVERHEAD_BYTES + "ws_2".len() + "https://example.com".len()
        );

        let mcp_call = OutputItem::McpCall(McpCall {
            agent: None,
            id: "mcp_1".to_owned(),
            server_label: "srv".to_owned(),
            name: "tool1".to_owned(),
            arguments: "{}".to_owned(),
            status: Some(McpCallStatus::Completed),
            approval_request_id: None,
            output: Some("result_output".to_owned()),
            error: Some(McpCallError::Text("error_msg".to_owned())),
        });
        assert_eq!(
            mcp_call.retained_bytes(),
            RETAINED_CONTAINER_OVERHEAD_BYTES
                + "mcp_1".len()
                + "srv".len()
                + "tool1".len()
                + "{}".len()
                + "result_output".len()
                + "error_msg".len()
        );

        let mcp_list = OutputItem::McpListTools(McpListTools {
            agent: None,
            id: "list_1".to_owned(),
            server_label: "srv".to_owned(),
            tools: vec![McpListTool {
                name: "test_tool".to_owned(),
                description: Some("a tool".to_owned()),
                input_schema: serde_json::json!({"type": "object", "prop": "val"}),
                annotations: None,
            }],
            error: Some("list_err".to_owned()),
        });
        assert!(mcp_list.retained_bytes() > RETAINED_CONTAINER_OVERHEAD_BYTES + "list_1".len());

        let reasoning = OutputItem::Reasoning(ReasoningOutput {
            agent: None,
            id: "rs_1".to_owned(),
            status: Some(crate::types::ReasoningStatus::Completed),
            content: vec![ReasoningTextContent::new("thought")],
            summary: vec![],
            encrypted_content: Some(OpaqueReasoning::try_from("encrypted_blob".to_owned()).unwrap()),
        });
        assert_eq!(
            reasoning.retained_bytes(),
            RETAINED_CONTAINER_OVERHEAD_BYTES
                + "rs_1".len()
                + "encrypted_blob".len()
                + RETAINED_CONTAINER_OVERHEAD_BYTES
                + "thought".len()
        );
    }

    #[test]
    fn retained_accounting_covers_annotations_compaction_and_nested_arguments() {
        let annotation = serde_json::json!({"type": "url_citation", "url": "https://example.com", "title": "x"});
        let mut part = OutputTextContent::new("body");
        part.annotations = Some(vec![crate::types::io::OutputAnnotation::Other(annotation.clone())]);
        let mut message = OutputMessage::new("msg_1", crate::types::event::MessageStatus::Completed);
        message.content = vec![part.into()];
        assert_eq!(
            OutputItem::Message(message).retained_bytes(),
            RETAINED_CONTAINER_OVERHEAD_BYTES
                + "msg_1".len()
                + "assistant".len()
                + "output_text".len()
                + RETAINED_CONTAINER_OVERHEAD_BYTES
                + "body".len()
                + annotation.retained_bytes()
        );
        assert!(annotation.retained_bytes() >= "url_citation".len() + "https://example.com".len());

        let compaction = OutputItem::Compaction(CompactionItem {
            agent: None,
            id: Some("cmp_1".to_owned()),
            encrypted_content: "x".repeat(1000),
        });
        assert_eq!(
            compaction.retained_bytes(),
            RETAINED_CONTAINER_OVERHEAD_BYTES + "cmp_1".len() + 1000
        );

        let nested = serde_json::json!({"query": {"terms": ["a".repeat(100), "b".repeat(200)]}});
        let tool_search = OutputItem::ToolSearchCall(ToolSearchCall {
            agent: None,
            id: "ts_1".to_owned(),
            call_id: Some("call_1".to_owned()),
            execution: crate::types::tools::ToolSearchExecution::Client,
            arguments: nested.clone(),
            status: crate::types::tools::ToolSearchStatus::Completed,
        });
        assert!(nested.retained_bytes() >= 300);
        assert_eq!(
            tool_search.retained_bytes(),
            RETAINED_CONTAINER_OVERHEAD_BYTES + "ts_1".len() + "call_1".len() + nested.retained_bytes()
        );
    }

    #[test]
    fn retained_account_charges_grows_and_reconciles_once() {
        let budget = ExecutorResponseBudget::with_limit(100);
        let mut account = RetainedAccount::default();
        account.charge(Some(&budget), 10).unwrap();
        assert_eq!(account.accounted(), 10);

        // Growth is the measured difference of one mutation, never the payload size.
        let mut text = String::from("abc");
        account
            .grow(Some(&budget), &mut text, String::len, |text| text.push_str("de"))
            .unwrap();
        assert_eq!(account.accounted(), 12);
        account
            .grow(Some(&budget), &mut text, String::len, |text| *text = "ab".to_owned())
            .unwrap();
        assert_eq!(account.accounted(), 12, "shrinking retains the prior charge");

        // Reconciliation charges only the unaccounted remainder, then is idempotent.
        account.reconcile(Some(&budget), 40).unwrap();
        assert_eq!(account.accounted(), 40);
        account.reconcile(Some(&budget), 40).unwrap();
        account.reconcile(Some(&budget), 30).unwrap();
        assert_eq!(account.accounted(), 40);
        assert_eq!(budget.used(), 40);

        let error = account
            .charge(Some(&budget), 61)
            .expect_err("budget ceiling is enforced");
        assert!(matches!(
            error,
            ExecutorError::ResourceLimitExceeded {
                limit: ResourceLimit::ResponseBudget,
                max_bytes: 100
            }
        ));
        assert_eq!(
            account.accounted(),
            40,
            "a rejected charge leaves the account unchanged"
        );
    }

    #[test]
    fn released_bytes_are_given_back_and_never_below_zero() {
        let budget = ExecutorResponseBudget::with_limit(100);
        budget.consume(100).expect("within the limit");
        assert!(budget.consume(1).is_err());
        budget.release(40);
        assert_eq!(budget.used(), 60);
        budget.consume(40).expect("released bytes can be charged again");
        budget.release(1_000);
        assert_eq!(budget.used(), 0);
    }
}
