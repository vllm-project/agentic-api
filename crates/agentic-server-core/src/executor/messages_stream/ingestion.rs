//! Validate one normalized upstream event and assemble the current inference round.
use serde_json::Value;

use super::{BufferedBlock, MessagesStreamAccumulator, RoundState};
use crate::events::messages::{BlockEvent, BlockPhase, MessagesEvent};
use crate::executor::messages_usage::has_fallback;
use crate::tool::messages::RoundBlockKind;

/// Maximum upstream SSE bytes one Messages turn may retain across its rounds.
///
/// This bounds buffered content and reconstructed history for every request,
/// including stateless turns that are not persisted as a thread. Exceeding it
/// ends the turn with an `api_error` event instead of growing memory without
/// bound. The limit is fixed; operators cannot raise it per deployment yet.
pub(super) const MAX_MESSAGES_TURN_BYTES: usize = 32 * 1024 * 1024;

/// Maximum `tool_use` blocks one Messages round may contain.
///
/// Pending calls are retained until the round completes and, for client tools,
/// until the client answers. Bounding them keeps one round from turning a small
/// request into an unbounded fan-out of dispatchable calls.
pub(super) const MAX_MESSAGES_TOOL_CALLS_PER_ROUND: usize = 128;

pub(super) enum IngestedEvent {
    Start(Value),
    Block(BlockEvent, RoundBlockKind),
    Error(Value),
    Invalid(&'static str),
}

impl MessagesStreamAccumulator {
    pub(super) fn ingest_line(&mut self, line: &str) -> Option<IngestedEvent> {
        self.try_ingest(line).unwrap_or_else(|message| {
            self.round_state = RoundState::Failed;
            Some(IngestedEvent::Invalid(message))
        })
    }

    fn try_ingest(&mut self, line: &str) -> Result<Option<IngestedEvent>, &'static str> {
        self.turn_bytes = self.turn_bytes.saturating_add(line.len());
        if self.turn_bytes > MAX_MESSAGES_TURN_BYTES {
            return Err("Messages stream exceeds the turn byte limit");
        }
        let Some(event) = MessagesEvent::from_line(line)? else {
            return Ok(None);
        };
        match event {
            MessagesEvent::Error(wire) => {
                self.round_state = RoundState::UpstreamError;
                Ok(Some(IngestedEvent::Error(wire)))
            }
            MessagesEvent::Start(wire) => {
                if self.round_started {
                    return Err("duplicate message_start in upstream Messages stream");
                }
                if wire["message"]["id"].as_str().is_none_or(str::is_empty) {
                    return Err("invalid identifier in upstream Messages stream");
                }
                self.round_started = true;
                self.observe_usage(wire["message"].get("usage"));
                Ok(Some(IngestedEvent::Start(wire)))
            }
            _ if !self.round_started => Err("upstream Messages event before message_start"),
            MessagesEvent::Block(phase, wire) => {
                let event = BlockEvent::new(phase, wire)?;
                let kind = self.ingest_block(&event)?;
                Ok(Some(IngestedEvent::Block(event, kind)))
            }
            MessagesEvent::Delta(wire) => {
                if self.blocks.values().any(|block| !block.closed) {
                    return Err("invalid message_delta ordering in upstream Messages stream");
                }
                self.observe_usage(wire.get("usage"));
                self.final_message_delta = Some(wire);
                Ok(None)
            }
            MessagesEvent::Stop => {
                if self.thread_message_id.is_some() && self.stop_reason().is_none() {
                    return Err("upstream thread stream ended without a stop reason");
                }
                if self.blocks.values().any(|block| !block.closed) {
                    return Err("upstream Messages stream ended with open content blocks");
                }
                self.round_state = RoundState::Completed;
                Ok(None)
            }
        }
    }

    fn observe_usage(&mut self, usage: Option<&Value>) {
        self.fallback |= has_fallback(usage);
        self.usage.observe(usage);
    }

    fn ingest_block(&mut self, event: &BlockEvent) -> Result<RoundBlockKind, &'static str> {
        const INVALID_TRANSITION: &str = "invalid content block transition in upstream Messages stream";
        if event.phase == BlockPhase::Start {
            if self.final_message_delta.is_some() {
                return Err("invalid message_delta ordering in upstream Messages stream");
            }
            if self.blocks.contains_key(&event.index) {
                return Err(INVALID_TRANSITION);
            }
            let block = &event.wire["content_block"];
            let kind = RoundBlockKind::classify(block, &self.registry, &self.gateway_map);
            if kind != RoundBlockKind::Other {
                if self.tool_ids.len() >= MAX_MESSAGES_TOOL_CALLS_PER_ROUND {
                    return Err("Messages stream exceeds the tool-call limit");
                }
                let id = block["id"].as_str().unwrap_or_default();
                if id.is_empty() || block["name"].as_str().is_none_or(str::is_empty) {
                    return Err("invalid identifier in upstream Messages stream");
                }
                if !self.tool_ids.insert(id.to_owned()) {
                    return Err("duplicate tool identifier in upstream Messages stream");
                }
            }
            self.blocks.insert(
                event.index,
                BufferedBlock {
                    closed: false,
                    block: block.clone(),
                    input_json: if kind != RoundBlockKind::Other
                        && block["input"].as_object().is_some_and(|i| !i.is_empty())
                    {
                        block["input"].to_string()
                    } else {
                        String::new()
                    },
                    kind,
                    parsed_input: None,
                },
            );
            return Ok(kind);
        }
        let block = self
            .blocks
            .get_mut(&event.index)
            .filter(|block| !block.closed)
            .ok_or(INVALID_TRANSITION)?;
        if event.phase == BlockPhase::Stop {
            if matches!(block.block["type"].as_str(), Some("tool_use" | "server_tool_use")) {
                let _ = block.input();
            }
            block.closed = true;
        } else {
            block.apply_delta(&event.wire["delta"])?;
        }
        Ok(block.kind)
    }
}

#[cfg(test)]
mod tests {
    use super::super::MessagesRoundDecision;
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
        let content = acc.terminal_content(MessagesRoundDecision::Finish).unwrap();
        assert_eq!(content[0]["input"], json!({"query":"delta"}));
    }

    #[test]
    fn a_stateless_turn_over_the_byte_limit_fails_without_persisting() {
        let mut acc = MessagesStreamAccumulator {
            turn_bytes: MAX_MESSAGES_TURN_BYTES,
            ..Default::default()
        };
        let events = acc.push("data: {}");
        assert_eq!(events.len(), 1);
        assert!(events[0].contains("turn byte limit"), "{}", events[0]);
        assert!(acc.has_error());
    }

    #[test]
    fn the_turn_byte_limit_spans_rounds() {
        let line = "data: {}";
        let mut acc = MessagesStreamAccumulator {
            turn_bytes: MAX_MESSAGES_TURN_BYTES - line.len(),
            ..Default::default()
        };
        acc.begin_round();
        assert!(acc.push(line).is_empty());
        acc.begin_round();
        let events = acc.push(line);
        assert_eq!(events.len(), 1);
        assert!(events[0].contains("turn byte limit"), "{}", events[0]);
    }

    #[test]
    fn a_round_over_the_tool_call_limit_fails() {
        let mut acc = MessagesStreamAccumulator::default();
        acc.push(r#"data: {"type":"message_start","message":{"id":"m"}}"#);
        for index in 0..MAX_MESSAGES_TOOL_CALLS_PER_ROUND {
            let event = json!({
                "type": "content_block_start",
                "index": index,
                "content_block": {
                    "type": "tool_use",
                    "id": format!("call_{index}"),
                    "name": "client_function",
                    "input": {}
                }
            });
            assert_eq!(acc.push(&format!("data: {event}")).len(), 1);
        }
        let overflow = json!({
            "type": "content_block_start",
            "index": MAX_MESSAGES_TOOL_CALLS_PER_ROUND,
            "content_block": {
                "type": "tool_use",
                "id": "call_overflow",
                "name": "client_function",
                "input": {}
            }
        });
        let events = acc.push(&format!("data: {overflow}"));
        assert_eq!(events.len(), 1);
        assert!(events[0].contains("tool-call limit"), "{}", events[0]);
        assert!(acc.has_error());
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
