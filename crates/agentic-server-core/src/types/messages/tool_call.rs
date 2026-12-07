//! Completed tool-call data shared by the Messages JSON and SSE adapters.

pub(crate) use crate::types::tools::{ToolInputError as MessagesToolInputError, parse_input};
use serde_json::{Map, Value};

/// Arguments stay arbitrary JSON, but a dispatchable input must be an object.
#[derive(Debug)]
pub(crate) struct MessagesToolCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) input: Result<Map<String, Value>, MessagesToolInputError>,
}

impl MessagesToolCall {
    pub(crate) fn from_block(block: &Value, input: Result<Map<String, Value>, MessagesToolInputError>) -> Self {
        Self {
            id: block["id"].as_str().unwrap_or_default().to_owned(),
            name: block["name"].as_str().unwrap_or_default().to_owned(),
            input,
        }
    }
}
