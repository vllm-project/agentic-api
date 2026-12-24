//! Shared `OpenAI` and Anthropic API error wire envelopes.

use serde::Serialize;

use crate::utils::common::serialize_to_vec_or_default;

#[derive(Debug, Clone, Serialize)]
pub struct OpenAiErrorBody<'a> {
    pub message: &'a str,
    #[serde(rename = "type")]
    pub error_type: &'a str,
    /// `None` omits `param`; `Some(None)` writes `null`; `Some(Some(p))` writes `p`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub param: Option<Option<&'a str>>,
    pub code: Option<&'a str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OpenAiErrorEnvelope<'a> {
    pub error: OpenAiErrorBody<'a>,
}

impl OpenAiErrorEnvelope<'_> {
    #[must_use]
    pub fn json_bytes(message: &str, error_type: &str, param: Option<Option<&str>>, code: Option<&str>) -> Vec<u8> {
        let error = OpenAiErrorBody {
            message,
            error_type,
            param,
            code,
        };
        serialize_to_vec_or_default(&OpenAiErrorEnvelope { error })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AnthropicErrorBody<'a> {
    #[serde(rename = "type")]
    pub error_type: &'a str,
    pub message: &'a str,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename = "error")]
pub struct AnthropicErrorEnvelope<'a> {
    pub error: AnthropicErrorBody<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<&'a str>,
}

impl AnthropicErrorEnvelope<'_> {
    #[must_use]
    pub fn json_bytes(error_type: &str, message: &str, request_id: Option<&str>) -> Vec<u8> {
        let error = AnthropicErrorBody { error_type, message };
        serialize_to_vec_or_default(&AnthropicErrorEnvelope { error, request_id })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn decode(bytes: &[u8]) -> Value {
        serde_json::from_slice(bytes).expect("valid JSON envelope")
    }

    #[test]
    fn openai_envelope_handles_omitted_null_and_named_param() {
        assert_eq!(
            decode(&OpenAiErrorEnvelope::json_bytes(
                "missing token",
                "authentication_error",
                None,
                Some("invalid_token"),
            )),
            json!({
                "error": {
                    "message": "missing token",
                    "type": "authentication_error",
                    "code": "invalid_token"
                }
            })
        );
        assert_eq!(
            decode(&OpenAiErrorEnvelope::json_bytes(
                "rate limited",
                "rate_limit_error",
                Some(None),
                Some("rate_limit_exceeded"),
            )),
            json!({
                "error": {
                    "message": "rate limited",
                    "type": "rate_limit_error",
                    "param": null,
                    "code": "rate_limit_exceeded"
                }
            })
        );
        assert_eq!(
            decode(&OpenAiErrorEnvelope::json_bytes(
                "bad input",
                "invalid_request_error",
                Some(Some("input")),
                None,
            )),
            json!({
                "error": {
                    "message": "bad input",
                    "type": "invalid_request_error",
                    "param": "input",
                    "code": null
                }
            })
        );
    }

    #[test]
    fn anthropic_envelope_omits_or_includes_request_id() {
        assert_eq!(
            String::from_utf8(AnthropicErrorEnvelope::json_bytes(
                "invalid_request",
                "limit must be between 1 and 100",
                None,
            ))
            .unwrap(),
            r#"{"type":"error","error":{"type":"invalid_request","message":"limit must be between 1 and 100"}}"#
        );
        assert_eq!(
            decode(&AnthropicErrorEnvelope::json_bytes(
                "rate_limit_error",
                "slow down",
                Some("req_123"),
            )),
            json!({
                "type": "error",
                "error": {
                    "type": "rate_limit_error",
                    "message": "slow down"
                },
                "request_id": "req_123"
            })
        );
    }
}
