//! Synchronous Messages event validation and block ingestion.

use serde_json::Value;

use super::{BufferedBlock, MessagesStreamAccumulator, RoundState, error_sse, sse};
use crate::events::{ClassifiedSseLine, SseLine};
use crate::executor::messages_connector::mixed_mcp_continuation;
use crate::executor::messages_threads::MAX_CHECKPOINT_BYTES;
use crate::executor::messages_tools::is_gateway_call;
use crate::executor::messages_usage::has_fallback;
use crate::utils::common::deserialize_from_str;

/// One client SSE frame and whether it carries output text.
pub(super) type Frame = (String, bool);

impl MessagesStreamAccumulator {
    /// Translate one upstream SSE line into zero or more client SSE lines.
    pub(super) fn push(&mut self, line: &str) -> Vec<String> {
        self.pushed_text = false;
        if self.thread_message_id.is_some() {
            self.thread_bytes = self.thread_bytes.saturating_add(line.len());
            if self.thread_bytes > MAX_CHECKPOINT_BYTES {
                return self.fail("Messages thread stream exceeds the storage limit");
            }
        }
        let ClassifiedSseLine::Data(data) = SseLine::parse(line) else {
            return Vec::new();
        };
        let Ok(mut event) = deserialize_from_str::<Value>(data.as_str()) else {
            self.round_state = RoundState::Failed;
            return vec![error_sse("invalid JSON in upstream Messages stream")];
        };
        if !self.round_started
            && matches!(
                event["type"].as_str(),
                Some(
                    "content_block_start"
                        | "content_block_delta"
                        | "content_block_stop"
                        | "message_delta"
                        | "message_stop"
                )
            )
        {
            return self.fail("upstream Messages event before message_start");
        }
        if matches!(
            event["type"].as_str(),
            Some("content_block_start" | "content_block_delta" | "content_block_stop")
        ) && event.get("index").and_then(Value::as_u64).is_none()
        {
            return self.fail("invalid content block index in upstream Messages stream");
        }
        let payload_field = match event["type"].as_str() {
            Some("content_block_start") => Some("content_block"),
            Some("content_block_delta") => Some("delta"),
            _ => None,
        };
        if let Some(field) = payload_field
            && event[field]["type"].as_str().is_none_or(str::is_empty)
        {
            return self.fail("invalid content block payload in upstream Messages stream");
        }
        match event.get("type").and_then(Value::as_str) {
            Some("message_start") => self.on_message_start(&event),
            Some("content_block_start") => self.on_block_start(&mut event),
            Some("content_block_delta") => self.on_block_delta(&mut event),
            Some("content_block_stop") => self.on_block_stop(&mut event),
            Some("message_delta") => {
                // Buffer as the (possibly) final terminal; suppress mid-loop.
                self.fallback |= has_fallback(event.get("usage"));
                self.usage.observe(event.get("usage"));
                self.final_message_delta = Some(event);
                Vec::new()
            }
            Some("error") => {
                self.round_state = RoundState::UpstreamError;
                vec![sse("error", &event)]
            }
            Some("message_stop") => {
                if self.thread_message_id.is_some() && self.stop_reason().is_none() {
                    return self.fail("upstream thread stream ended without a stop reason");
                }
                if self.blocks.values().any(|block| !block.closed) {
                    self.round_state = RoundState::Failed;
                    return vec![error_sse("upstream Messages stream ended with open content blocks")];
                }
                // A pending mixed-round call must retain valid arguments for replay.
                // Never publish the history-only empty fallback as a new executable call.
                let pending_mcp = mixed_mcp_continuation(self.has_client_tool_use, self.stop_reason());
                if pending_mcp
                    && self.blocks.values_mut().any(|block| {
                        block.is_gateway_tool
                            && self
                                .registry
                                .mcp_tool(block.block["name"].as_str().unwrap_or_default())
                                .is_some()
                            && block.input().is_err()
                    })
                {
                    return self.fail("invalid arguments in pending MCP call");
                }
                self.round_state = RoundState::Completed;
                // `finish` emits the single client-visible terminal at loop end.
                Vec::new()
            }
            // Unknown events do not end the round.
            _ => Vec::new(),
        }
    }

    fn fail(&mut self, message: &str) -> Vec<String> {
        self.round_state = RoundState::Failed;
        vec![error_sse(message)]
    }

    fn on_message_start(&mut self, event: &Value) -> Vec<String> {
        if self.round_started {
            return self.fail("duplicate message_start in upstream Messages stream");
        }
        if event["message"]["id"].as_str().is_none_or(str::is_empty) {
            return self.fail("invalid identifier in upstream Messages stream");
        }
        self.round_started = true;
        self.fallback |= has_fallback(event["message"].get("usage"));
        // Later rounds' message_start is suppressed, but its usage still counts.
        self.usage.observe(event["message"].get("usage"));
        if self.message_started {
            return Vec::new();
        }
        self.message_started = true;
        let mut event = event.clone();
        if let Some(id) = &self.thread_message_id {
            event["message"]["id"] = Value::String(id.clone());
        }
        vec![sse("message_start", &event)]
    }

    fn on_block_start(&mut self, event: &mut Value) -> Vec<String> {
        let up_index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
        if self.blocks.contains_key(&up_index) {
            return self.fail("invalid content block transition in upstream Messages stream");
        }
        let block_type = event["content_block"]["type"].as_str().unwrap_or_default();
        let name = event["content_block"]["name"].as_str().unwrap_or_default();

        if block_type == "tool_use"
            && (name.is_empty() || event["content_block"]["id"].as_str().is_none_or(str::is_empty))
        {
            return self.fail("invalid identifier in upstream Messages stream");
        }

        if block_type == "tool_use" {
            let id = event["content_block"]["id"].as_str().unwrap_or_default();
            if !self.tool_ids.insert(id.to_owned()) {
                return self.fail("duplicate tool identifier in upstream Messages stream");
            }
        }

        // Buffer every block for history reconstruction (F3), preserving order.
        let is_gateway_tool = block_type == "tool_use" && is_gateway_call(name, &self.registry, &self.gateway_map);
        self.blocks.insert(
            up_index,
            BufferedBlock {
                closed: false,
                block: event["content_block"].clone(),
                input_json: (block_type == "tool_use")
                    .then(|| event["content_block"]["input"].as_object())
                    .flatten()
                    .filter(|input| !input.is_empty())
                    .map_or_else(String::new, |input| Value::Object(input.clone()).to_string()),
                is_gateway_tool,
                parsed_input: None,
            },
        );

        if block_type == "tool_use" {
            if is_gateway_tool {
                // Suppress gateway-owned tool_use from the client; it stays in the
                // buffered history only and drives the loop. A native call is
                // shown if its round runs it, so it and the rest of the round
                // wait for the round's end in its place.
                self.suppressed_indices.insert(up_index);
                if self.native.tool(name).is_some() || self.registry.mcp_tool(name).is_some() {
                    self.held.push(std::mem::take(event));
                }
                return Vec::new();
            }
            // A client-owned tool_use: the client must execute it, so this round
            // is terminal (E7). Forward it (below) and stop the loop.
            self.has_client_tool_use = true;
        }
        if !self.held.is_empty() {
            self.held.push(std::mem::take(event));
            return Vec::new();
        }
        self.forward_live(event)
    }

    fn on_block_delta(&mut self, event: &mut Value) -> Vec<String> {
        let up_index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
        if self.blocks.get(&up_index).is_none_or(|block| block.closed) {
            return self.fail("invalid content block transition in upstream Messages stream");
        }
        let fragment_field = match event["delta"]["type"].as_str() {
            Some("text_delta") => Some(("text", "text")),
            Some("thinking_delta") => Some(("thinking", "thinking")),
            Some("signature_delta") => Some(("signature", "thinking")),
            Some("input_json_delta") => Some(("partial_json", "tool_use")),
            _ => None,
        };
        if let Some((field, expected_block)) = fragment_field {
            if !event["delta"][field].is_string() {
                return self.fail("invalid content block delta in upstream Messages stream");
            }
            let block_kind = self
                .blocks
                .get(&up_index)
                .and_then(|block| block.block["type"].as_str());
            if matches!(block_kind, Some("text" | "thinking" | "tool_use")) && block_kind != Some(expected_block) {
                return self.fail("incompatible content block delta in upstream Messages stream");
            }
        }
        // Accumulate the delta into the buffered block (for history — F3),
        // regardless of whether it is forwarded to the client.
        if let Some(buffered) = self.blocks.get_mut(&up_index) {
            buffered.apply_delta(&event["delta"]);
        }
        // A suppressed gateway tool_use is not forwarded to the client (its
        // input_json_delta was just buffered above).
        if self.suppressed_indices.contains(&up_index) {
            return Vec::new();
        }
        self.forward_or_hold(event)
    }

    fn on_block_stop(&mut self, event: &mut Value) -> Vec<String> {
        let up_index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
        if self.blocks.get(&up_index).is_none_or(|block| block.closed) {
            return self.fail("invalid content block transition in upstream Messages stream");
        }
        if let Some(block) = self.blocks.get_mut(&up_index) {
            block.closed = true;
        }
        if self.suppressed_indices.contains(&up_index) {
            return Vec::new();
        }
        self.forward_or_hold(event)
    }

    /// Forward a delta or stop of a block the client sees, or hold it with its
    /// block, which started after the round's first native call and has no
    /// client index until the round ends.
    fn forward_or_hold(&mut self, event: &mut Value) -> Vec<String> {
        let up_index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
        if self.index_map.contains_key(&up_index) {
            return self.forward_live(event);
        }
        if !self.held.is_empty() {
            self.held.push(std::mem::take(event));
        }
        Vec::new()
    }

    fn forward_live(&mut self, event: &mut Value) -> Vec<String> {
        let Some((frame, text)) = self.forward(std::mem::take(event)) else {
            return Vec::new();
        };
        self.pushed_text = text;
        vec![frame]
    }

    /// Give one upstream block event its client index and frame it: a block's
    /// start takes the next contiguous client index, its deltas and stop reuse
    /// it. Live events and the events a round releases at its end both reach
    /// the client through here.
    pub(super) fn forward(&mut self, mut event: Value) -> Option<Frame> {
        let up_index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
        if event["type"] == "content_block_start" {
            let index = self.next_client_index();
            self.index_map.insert(up_index, index);
        }
        let index = *self.index_map.get(&up_index)?;
        event["index"] = Value::from(index);
        let text = event["delta"]["type"] == "text_delta";
        let name = event["type"].as_str()?;
        Some((sse(name, &event), text))
    }

    pub(super) fn next_client_index(&mut self) -> u32 {
        let index = self.next_index;
        self.next_index += 1;
        index
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tool_input_accepts_a_nonempty_start_or_streamed_fragments_without_inventing_arguments() {
        for (input, fragment, expected) in [
            (Some(json!({"query":"你好"})), None, Some(json!({"query":"你好"}))),
            (
                Some(json!({})),
                Some(r#"{"query":"rust"}"#),
                Some(json!({"query":"rust"})),
            ),
            (Some(json!({})), None, None),
            (None, None, None),
            (Some(json!(["invalid"])), None, None),
            (Some(json!({"query":"start"})), Some(r#"{"query":"delta"}"#), None),
        ] {
            let mut acc = super::super::tests::acc();
            acc.push(r#"data: {"type":"message_start","message":{"id":"m"}}"#);
            let mut block = json!({"type":"tool_use", "id":"call", "name":"web_search"});
            if let Some(input) = input {
                block["input"] = input;
            }
            acc.push(&format!(
                "data: {}",
                json!({"type":"content_block_start", "index":0, "content_block":block})
            ));
            if let Some(fragment) = fragment {
                acc.push(&format!(
                    "data: {}",
                    json!({"type":"content_block_delta", "index":0,
                    "delta":{"type":"input_json_delta", "partial_json":fragment}})
                ));
            }
            acc.push(r#"data: {"type":"content_block_stop","index":0}"#);
            let (_, calls) = acc.take_round();
            let call = calls.into_iter().next().unwrap();
            match expected {
                Some(expected) => assert_eq!(Value::Object(call.input.unwrap()), expected),
                None => assert!(call.input.is_err()),
            }
        }
    }

    #[test]
    fn upstream_server_tool_history_uses_streamed_arguments() {
        let mut acc = MessagesStreamAccumulator::default();
        acc.push(r#"data: {"type":"message_start","message":{"id":"m"}}"#);
        acc.push(r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"s","name":"web_search","input":{"query":"start"}}}"#);
        acc.push(r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"delta\"}"}}"#);
        acc.push(r#"data: {"type":"content_block_stop","index":0}"#);
        let content = acc.terminal_content().unwrap();
        assert_eq!(content[0]["input"], json!({"query":"delta"}));
    }

    #[test]
    fn tool_identifiers_are_scoped_to_each_round() {
        let mut acc = MessagesStreamAccumulator::default();
        for _ in 0..2 {
            acc.begin_round();
            acc.push(r#"data: {"type":"message_start","message":{"id":"m"}}"#);
            let events = acc.push(
                r#"data: {"type":"content_block_start","index":0,
                "content_block":{"type":"tool_use","id":"call","name":"client_function","input":{}}}"#,
            );
            assert_eq!(events.len(), 1);
            assert!(events[0].starts_with("event: content_block_start"));
        }
    }
}
