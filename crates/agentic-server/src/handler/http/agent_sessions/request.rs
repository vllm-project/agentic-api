//! Typed Agents request decoding and provider-compatible field errors.

use axum::response::Response;
use serde::de::DeserializeOwned;
use serde_json::{Deserializer, Value};

use agentic_core::types::agent_sessions::requests::SessionRequestError;
use agentic_core::types::agent_sessions::tools::{AgentHistory, AgentMcp, AgentMemory, AgentWebSearch};
use agentic_core::types::tools::FunctionToolParam;

use super::error_response;

pub(super) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, Box<Response>> {
    let mut decoder = Deserializer::from_slice(bytes);
    let value = serde_path_to_error::deserialize(&mut decoder).map_err(|error| {
        let path = error.path().to_string();
        let message = error.inner().to_string();
        let rejection = if let Some(field) = message
            .strip_prefix("missing field `")
            .and_then(|rest| rest.split('`').next())
        {
            let param = if path == "." {
                field.to_owned()
            } else {
                format!("{path}.{field}")
            };
            SessionRequestError {
                kind: "invalid_request_error".into(),
                code: Some("missing_required_parameter".into()),
                message: format!("Missing required parameter: '{param}'."),
                param: Some(param),
            }
        } else {
            tool_field_error(bytes, &path)
                .or_else(|| invalid_multi_agent_type(&path, &message))
                .or_else(|| wire_error(&path, &message))
                .or_else(|| invalid_tool_kind(&path, &message))
                .unwrap_or_else(|| SessionRequestError::invalid(message, None))
        };
        Box::new(error_response(rejection.into()))
    })?;
    decoder.end().map_err(|error| {
        Box::new(error_response(
            SessionRequestError::invalid(error.to_string(), None).into(),
        ))
    })?;
    Ok(value)
}

/// Serde's internally tagged enums lose the field path inside their variant. On rejection only,
/// diagnose the same derived payload type directly so errors identify the actual tool field.
fn tool_field_error(bytes: &[u8], path: &str) -> Option<SessionRequestError> {
    fn diagnose<T: DeserializeOwned>(tool: Value, path: &str) -> Option<SessionRequestError> {
        let error = serde_path_to_error::deserialize::<_, T>(tool).err()?;
        let field = error.path().to_string();
        let message = error.inner().to_string();
        if field == "." || !message.starts_with("invalid type: ") {
            return None;
        }
        wire_error(&format!("{path}.{field}"), &message)
    }
    let index = path
        .strip_prefix("agent.tools[")?
        .strip_suffix(']')?
        .parse::<usize>()
        .ok()?;
    let body: Value = serde_json::from_slice(bytes).ok()?;
    let mut tool = body.pointer(&format!("/agent/tools/{index}"))?.clone();
    let kind = tool.as_object_mut()?.remove("type")?;
    match kind.as_str()? {
        "function" => diagnose::<FunctionToolParam>(tool, path),
        "web_search" => diagnose::<AgentWebSearch>(tool, path),
        "mcp" => diagnose::<AgentMcp>(tool, path),
        "history" => diagnose::<AgentHistory>(tool, path),
        "memory" => diagnose::<AgentMemory>(tool, path),
        _ => None,
    }
}

fn wire_error(path: &str, message: &str) -> Option<SessionRequestError> {
    if let Some(field) = message
        .strip_prefix("unknown field `")
        .and_then(|rest| rest.split('`').next())
    {
        let param = if path == "." {
            field.into()
        } else {
            format!("{path}.{field}")
        };
        return Some(SessionRequestError {
            kind: "invalid_request_error".into(),
            code: Some("unknown_parameter".into()),
            message: format!("Unknown parameter: '{param}'."),
            param: Some(param),
        });
    }
    let invalid = message.strip_prefix("invalid type: ")?;
    let (actual, expected) = invalid.split_once(", expected ")?;
    let actual = if actual.starts_with("integer") {
        "an integer"
    } else if actual.starts_with("boolean") {
        "a boolean"
    } else if actual.starts_with("floating point") {
        "a number"
    } else if actual.starts_with("string") {
        "a string"
    } else if actual == "sequence" {
        "an array"
    } else if actual == "map" {
        "an object"
    } else if actual == "null" || actual == "unit" {
        "null"
    } else {
        return None;
    };
    let expected = if path == "metadata" {
        "an object with string keys and string values"
    } else if expected.starts_with("a string") {
        "a string"
    } else if expected.starts_with("i64") {
        "an integer"
    } else if path == "agent.tools" && expected.starts_with("a sequence") {
        "an array of objects"
    } else if expected.starts_with("an object") || expected.starts_with("a map") || expected.starts_with("struct ") {
        "an object"
    } else {
        return None;
    };
    let label = if path == "." {
        "Invalid type".into()
    } else {
        format!("Invalid type for '{path}'")
    };
    Some(SessionRequestError {
        kind: "invalid_request_error".into(),
        code: Some("invalid_type".into()),
        message: format!("{label}: expected {expected}, but got {actual} instead."),
        param: (path != ".").then(|| path.into()),
    })
}

fn invalid_multi_agent_type(path: &str, message: &str) -> Option<SessionRequestError> {
    let expected = match path {
        "agent.multi_agent" => "an object",
        "agent.multi_agent.enabled" => "a boolean",
        "agent.multi_agent.max_concurrent_subagents" => "an integer",
        _ => return None,
    };
    let invalid = message.strip_prefix("invalid type: ")?;
    let actual = if invalid.starts_with("boolean") {
        "a boolean"
    } else if invalid.starts_with("string") {
        "a string"
    } else if invalid.starts_with("floating point") {
        "a decimal number"
    } else if invalid.starts_with("integer") {
        "an integer"
    } else if invalid.starts_with("sequence") {
        "an array"
    } else if invalid.starts_with("map") {
        "an object"
    } else if invalid.starts_with("null") {
        "null"
    } else {
        return None;
    };
    Some(SessionRequestError {
        kind: "invalid_request_error".into(),
        code: Some("invalid_type".into()),
        message: format!("Invalid type for '{path}': expected {expected}, but got {actual} instead."),
        param: Some(path.into()),
    })
}

fn invalid_tool_kind(path: &str, message: &str) -> Option<SessionRequestError> {
    let (index, field) = path.strip_prefix("agent.tools[")?.split_once(']')?;
    if !matches!(field, "" | ".type") {
        return None;
    }
    index.parse::<usize>().ok()?;
    let kind = message.strip_prefix("unknown variant `")?.split('`').next()?;
    // The provider's wire kinds include capabilities outside this environment-free implementation.
    let supported = [
        "function",
        "tool_search",
        "programmatic_tool_calling",
        "mcp",
        "web_search",
        "computer_use",
        "automations",
        "memory",
        "history",
    ];
    let param = format!("agent.tools[{index}].type");
    if supported.contains(&kind) {
        return Some(SessionRequestError {
            kind: "invalid_request_error".into(),
            code: Some("unsupported_value".into()),
            message: format!("Session tool '{kind}' is not supported yet."),
            param: Some(param),
        });
    }
    Some(SessionRequestError {
        kind: "invalid_request_error".into(),
        code: Some("invalid_value".into()),
        message: format!(
            "Invalid value: '{kind}'. Supported values are: 'function', 'tool_search', 'programmatic_tool_calling', 'mcp', 'web_search', 'computer_use', 'automations', 'memory', and 'history'."
        ),
        param: Some(param),
    })
}
