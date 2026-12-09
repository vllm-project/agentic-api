//! Assistant content blocks buffered across a streamed Messages round, the
//! gateway calls reconstructed from them, and their dispatch.

use serde_json::{Map, Value, json};

use crate::tool::messages::RoundBlockKind;
use crate::types::messages::tool_call::{MessagesToolCall, MessagesToolInputError, parse_input};

/// One assistant content block buffered across a round, so the full turn
/// (`thinking`/`text`/`signature`/`tool_use`, in order) can be reconstructed for
/// the next round's history — F3. The client-facing SSE is still forwarded live;
/// this is a parallel record for the fed-back conversation state.
pub(super) struct BufferedBlock {
    /// Whether this block received its upstream `content_block_stop`.
    pub(super) closed: bool,
    /// The `content_block` skeleton from `content_block_start`, mutated by deltas.
    pub(super) block: Value,
    /// Accumulated `input_json_delta` fragments for a `tool_use` block.
    pub(super) input_json: String,
    /// Tool ownership resolved at block start.
    pub(super) kind: RoundBlockKind,
    /// One parsed argument state shared by client projection and dispatch.
    pub(super) parsed_input: Option<Result<Map<String, Value>, MessagesToolInputError>>,
}

impl BufferedBlock {
    pub(super) fn apply_delta(&mut self, delta: &Value) -> Result<(), &'static str> {
        let (field, expected_block) = match delta["type"].as_str() {
            Some("text_delta") => ("text", "text"),
            Some("thinking_delta") => ("thinking", "thinking"),
            Some("signature_delta") => ("signature", "thinking"),
            Some("input_json_delta") => ("partial_json", "tool_use"),
            Some("citations_delta") => {
                if let Some(citation) = delta.get("citation") {
                    if self.block["citations"].is_null() {
                        self.block["citations"] = json!([]);
                    }
                    if let Some(citations) = self.block["citations"].as_array_mut() {
                        citations.push(citation.clone());
                    }
                }
                return Ok(());
            }
            _ => return Ok(()),
        };
        let fragment = delta[field]
            .as_str()
            .ok_or("invalid content block delta in upstream Messages stream")?;
        let kind = self.block["type"].as_str();
        if matches!(kind, Some("text" | "thinking" | "tool_use")) && kind != Some(expected_block) {
            return Err("incompatible content block delta in upstream Messages stream");
        }
        if field == "partial_json" {
            self.input_json.push_str(fragment);
            self.parsed_input = None;
        } else {
            append_str(&mut self.block, field, fragment);
        }
        Ok(())
    }

    /// The block with its streamed `tool_use` input, as history records it: an
    /// input that does not parse as an object is recorded as `{}`.
    pub(super) fn completed_block(&mut self) -> Value {
        let mut block = self.block.clone();
        if matches!(block["type"].as_str(), Some("tool_use" | "server_tool_use")) {
            block["input"] = history_input(self.input());
        }
        block
    }

    pub(super) fn input(&mut self) -> &Result<Map<String, Value>, MessagesToolInputError> {
        self.parsed_input.get_or_insert_with(|| parse_input(&self.input_json))
    }

    /// Finish the buffered block once. Dispatch and history share the parsed
    /// input; an invalid input remains an error on the call, never a dispatchable
    /// empty object. The legacy history fallback is preserved separately.
    pub(super) fn into_parts(self) -> (Value, Option<MessagesToolCall>) {
        let mut block = self.block;
        if !matches!(block["type"].as_str(), Some("tool_use" | "server_tool_use")) {
            return (block, None);
        }
        // Upstream server calls keep their streamed arguments in model history.
        // Only a gateway-owned tool_use produces an executable call.
        let input = self.parsed_input.unwrap_or_else(|| parse_input(&self.input_json));
        block["input"] = history_input(&input);
        let call = self
            .kind
            .is_gateway()
            .then(|| MessagesToolCall::from_block(&block, input));
        (block, call)
    }
}

/// The input history records for a streamed call.
fn history_input(input: &Result<Map<String, Value>, MessagesToolInputError>) -> Value {
    input
        .as_ref()
        .map_or_else(|_| json!({}), |object| Value::Object(object.clone()))
}

/// Append a streamed string fragment onto a string field of `block`, creating it
/// if absent.
fn append_str(block: &mut Value, field: &str, fragment: &str) {
    if let Some(Value::String(existing)) = block.get_mut(field) {
        existing.push_str(fragment);
    } else {
        block[field] = Value::from(fragment);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streamed_server_tool_use_keeps_its_input_in_history() {
        let mut block = BufferedBlock {
            closed: false,
            block: json!({"type": "server_tool_use", "id": "srvtoolu_01", "name": "web_search", "input": {}}),
            input_json: String::new(),
            kind: RoundBlockKind::Other,
            parsed_input: None,
        };
        block
            .apply_delta(&json!({"type": "input_json_delta", "partial_json": "{\"quer"}))
            .unwrap();
        block
            .apply_delta(&json!({"type": "input_json_delta", "partial_json": "y\":\"x\"}"}))
            .unwrap();
        block.closed = true;
        let (history, call) = block.into_parts();
        assert_eq!(
            history["input"],
            json!({"query": "x"}),
            "the next round keeps the upstream block"
        );
        assert!(call.is_none(), "an upstream server block never dispatches");
    }

    #[test]
    fn malformed_streamed_server_tool_use_input_becomes_an_empty_object() {
        let block = BufferedBlock {
            closed: true,
            block: json!({"type": "server_tool_use", "id": "s", "name": "web_search", "input": {}}),
            input_json: "{".to_owned(),
            kind: RoundBlockKind::Other,
            parsed_input: None,
        };
        let (history, call) = block.into_parts();
        assert_eq!(history["input"], json!({}));
        assert!(call.is_none());
    }

    #[test]
    fn string_deltas_reuse_existing_allocation() {
        let mut text = String::with_capacity(64);
        text.push_str("first");
        let allocation = text.as_ptr();
        let mut object = Map::new();
        object.insert("text".to_owned(), Value::String(text));
        let mut block = Value::Object(object);
        append_str(&mut block, "text", " second");
        append_str(&mut block, "text", " third");

        let accumulated = block["text"].as_str().expect("text remains a string");
        assert_eq!(accumulated, "first second third");
        assert!(
            std::ptr::eq(accumulated.as_ptr(), allocation),
            "appending within spare capacity must retain the existing allocation"
        );
    }

    #[test]
    fn history_fallback_preserves_the_argument_error_for_dispatch() {
        let mut block = BufferedBlock {
            closed: true,
            block: json!({"type":"tool_use", "id":"m1", "name":"mcp_echo"}),
            input_json: "{\"text\":".to_owned(),
            kind: RoundBlockKind::McpTool,
            parsed_input: None,
        };
        assert!(block.input().is_err());
        assert_eq!(block.completed_block()["input"], json!({}));
        let (_, call) = block.into_parts();
        assert!(call.unwrap().input.is_err());
    }
}
