//! Messages SSE serialization and error forwarding.

use serde::Serialize;
use serde_json::{Value, json};

use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::utils::common::{deserialize_from_str, serialize_to_string};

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
