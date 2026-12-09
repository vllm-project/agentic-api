//! Normalize Anthropic event kinds and indexes while preserving provider extensions.
use serde_json::Value;

use super::{ClassifiedSseLine, SseLine};
use crate::utils::common::deserialize_from_str;

pub(crate) enum MessagesEvent {
    Start(Value),
    Block(BlockPhase, Value),
    Delta(Value),
    Stop,
    Error(Value),
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum BlockPhase {
    Start,
    Delta,
    Stop,
}

pub(crate) struct BlockEvent {
    pub(crate) index: u64,
    pub(crate) phase: BlockPhase,
    pub(crate) wire: Value,
}

impl BlockEvent {
    pub(crate) fn new(phase: BlockPhase, wire: Value) -> Result<Self, &'static str> {
        let index = wire["index"]
            .as_u64()
            .ok_or("invalid content block index in upstream Messages stream")?;
        let payload = match phase {
            BlockPhase::Start => Some(&wire["content_block"]),
            BlockPhase::Delta => Some(&wire["delta"]),
            BlockPhase::Stop => None,
        };
        if payload.is_some_and(|p| p["type"].as_str().is_none_or(str::is_empty)) {
            return Err("invalid content block payload in upstream Messages stream");
        }
        Ok(Self { index, phase, wire })
    }
}

impl MessagesEvent {
    pub(crate) fn from_line(line: &str) -> Result<Option<Self>, &'static str> {
        let ClassifiedSseLine::Data(data) = SseLine::parse(line) else {
            return Ok(None);
        };
        let wire: Value =
            deserialize_from_str(data.as_str()).map_err(|_| "invalid JSON in upstream Messages stream")?;
        Ok(Some(match wire["type"].as_str() {
            Some("message_start") => Self::Start(wire),
            Some("content_block_start") => Self::Block(BlockPhase::Start, wire),
            Some("content_block_delta") => Self::Block(BlockPhase::Delta, wire),
            Some("content_block_stop") => Self::Block(BlockPhase::Stop, wire),
            Some("message_delta") => Self::Delta(wire),
            Some("message_stop") => Self::Stop,
            Some("error") => Self::Error(wire),
            _ => return Ok(None),
        }))
    }
}
