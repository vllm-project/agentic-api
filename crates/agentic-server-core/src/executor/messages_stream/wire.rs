//! Messages SSE delivery, serialization and error forwarding.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::{Value, json};

use super::ingestion::IngestedEvent;
use crate::events::messages::{BlockEvent, BlockPhase};
use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::executor::messages_server_tools::NativeServerTools;
use crate::tool::messages::RoundBlockKind;
use crate::utils::common::{deserialize_from_str, serialize_to_string};

pub(super) type Frame = (String, bool);

#[derive(Default)]
pub(super) struct Delivery {
    pub(super) started: bool,
    next_index: u32,
    indexes: HashMap<u64, u32>,
    pub(super) held: Vec<(BlockEvent, RoundBlockKind)>,
}

impl Delivery {
    pub(super) fn present(
        &mut self,
        event: IngestedEvent,
        thread_id: Option<&str>,
        native: NativeServerTools,
    ) -> Option<Frame> {
        match event {
            IngestedEvent::Invalid(message) => Some((error_sse(message), false)),
            IngestedEvent::Error(wire) => Some((sse("error", &wire), false)),
            IngestedEvent::Start(mut wire) => {
                if std::mem::replace(&mut self.started, true) {
                    return None;
                }
                if let Some(id) = thread_id {
                    wire["message"]["id"] = Value::from(id);
                }
                Some((sse("message_start", &wire), false))
            }
            IngestedEvent::Block(event, kind) => self.block(event, kind, native),
        }
    }

    pub(super) fn begin_round(&mut self) {
        self.indexes.clear();
        self.held.clear();
    }

    fn block(&mut self, event: BlockEvent, kind: RoundBlockKind, native: NativeServerTools) -> Option<Frame> {
        if kind.is_gateway() {
            if event.phase == BlockPhase::Start
                && (kind == RoundBlockKind::McpTool
                    || native
                        .tool(event.wire["content_block"]["name"].as_str().unwrap_or_default())
                        .is_some())
            {
                self.held.push((event, kind));
            }
            return None;
        }
        if !self.held.is_empty() && !self.indexes.contains_key(&event.index) {
            self.held.push((event, kind));
            return None;
        }
        self.forward(event)
    }

    pub(super) fn forward(&mut self, mut event: BlockEvent) -> Option<Frame> {
        if event.phase == BlockPhase::Start {
            let index = self.next_client_index();
            self.indexes.insert(event.index, index);
        }
        event.wire["index"] = Value::from(*self.indexes.get(&event.index)?);
        let text = event.wire["delta"]["type"] == "text_delta";
        Some((sse(event.wire["type"].as_str()?, &event.wire), text))
    }

    pub(super) fn next_client_index(&mut self) -> u32 {
        let index = self.next_index;
        self.next_index += 1;
        index
    }
}

pub(super) fn sse(event: &str, value: &Value) -> String {
    frame(event, &serialize_to_string(value).unwrap_or_default())
}

pub(super) fn serialize_sse(event: &str, value: &impl Serialize) -> ExecutorResult<String> {
    Ok(frame(event, &serialize_to_string(value)?))
}

fn frame(event: &str, data: &str) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

pub(super) fn error_sse(message: &str) -> String {
    let event = json!({"type": "error", "error": {"type": "api_error", "message": message}});
    let json = serialize_to_string(&event).unwrap_or_default();
    format!("event: error\ndata: {json}\n\n")
}

pub(super) fn executor_error_sse(error: &ExecutorError) -> String {
    if let ExecutorError::LLMRequest { body, .. } = error
        && let Ok(value) = deserialize_from_str::<Value>(body)
        && value.get("type").and_then(Value::as_str) == Some("error")
    {
        let data = if body.contains(['\r', '\n']) {
            serialize_to_string(&value).unwrap_or_else(|_| body.clone())
        } else {
            body.clone()
        };
        return format!("event: error\ndata: {data}\n\n");
    }
    error_sse(&error.to_string())
}

#[cfg(test)]
mod tests {
    use serde::{Serializer, ser::Error as _};

    use super::*;

    #[test]
    fn typed_frame_propagates_serialization_failure() {
        struct InvalidBlock;

        impl Serialize for InvalidBlock {
            fn serialize<S: Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
                Err(S::Error::custom("invalid test block"))
            }
        }

        let error = serialize_sse("content_block_start", &InvalidBlock).unwrap_err();
        assert!(matches!(error, ExecutorError::JsonError(source) if source.to_string() == "invalid test block"));
    }
}
