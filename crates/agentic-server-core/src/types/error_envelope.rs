//! Typed `OpenAI` and Anthropic API error envelopes shared across gateway crates.

use serde::Serialize;

use crate::utils::common::{serialize_to_value, serialize_to_vec_or_default};

/// Inner `error` object of an `OpenAI`-compatible error response.
#[derive(Debug, Clone, Serialize)]
pub struct OpenAiErrorBody<'a> {
    pub message: &'a str,
    #[serde(rename = "type")]
    pub error_type: &'a str,
    /// `None` omits `param`; `Some(None)` serializes `"param": null`;
    /// `Some(Some(p))` serializes `"param": p`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub param: Option<Option<&'a str>>,
    pub code: Option<&'a str>,
}

impl<'a> OpenAiErrorBody<'a> {
    #[must_use]
    pub const fn new(
        message: &'a str,
        error_type: &'a str,
        param: Option<Option<&'a str>>,
        code: Option<&'a str>,
    ) -> Self {
        Self {
            message,
            error_type,
            param,
            code,
        }
    }

    /// Serializes the inner `error` object to a JSON value.
    #[must_use]
    pub(crate) fn to_value(&self) -> serde_json::Value {
        serialize_to_value(self).unwrap_or_default()
    }

    /// Serializes `{"error": self}` to JSON bytes.
    #[must_use]
    pub fn to_envelope_bytes(&self) -> Vec<u8> {
        OpenAiErrorEnvelope { error: self.clone() }.to_json_bytes()
    }
}

/// Top-level `{"error": ...}` envelope for `OpenAI`-compatible endpoints.
#[derive(Debug, Clone, Serialize)]
pub struct OpenAiErrorEnvelope<'a> {
    pub error: OpenAiErrorBody<'a>,
}

impl OpenAiErrorEnvelope<'_> {
    /// Serializes the envelope to JSON bytes.
    #[must_use]
    pub fn to_json_bytes(&self) -> Vec<u8> {
        serialize_to_vec_or_default(self)
    }
}

/// Inner `error` object of an Anthropic Messages error response.
#[derive(Debug, Clone, Serialize)]
pub struct AnthropicErrorBody<'a> {
    #[serde(rename = "type")]
    pub error_type: &'a str,
    pub message: &'a str,
}

/// Top-level `{"type": "error", "error": ..., "request_id"?: ...}` envelope
/// for Anthropic Messages endpoints.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename = "error")]
pub struct AnthropicErrorEnvelope<'a> {
    pub error: AnthropicErrorBody<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<&'a str>,
}

impl AnthropicErrorEnvelope<'_> {
    /// Serializes the envelope to JSON bytes.
    #[must_use]
    pub fn to_json_bytes(&self) -> Vec<u8> {
        serialize_to_vec_or_default(self)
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
        let omitted = OpenAiErrorEnvelope {
            error: OpenAiErrorBody {
                message: "missing token",
                error_type: "authentication_error",
                param: None,
                code: Some("invalid_token"),
            },
        };
        assert_eq!(
            decode(&omitted.to_json_bytes()),
            json!({
                "error": {
                    "message": "missing token",
                    "type": "authentication_error",
                    "code": "invalid_token"
                }
            })
        );

        let explicit_null = OpenAiErrorEnvelope {
            error: OpenAiErrorBody {
                message: "rate limited",
                error_type: "rate_limit_error",
                param: Some(None),
                code: Some("rate_limit_exceeded"),
            },
        };
        assert_eq!(
            decode(&explicit_null.to_json_bytes()),
            json!({
                "error": {
                    "message": "rate limited",
                    "type": "rate_limit_error",
                    "param": null,
                    "code": "rate_limit_exceeded"
                }
            })
        );

        let named_param = OpenAiErrorEnvelope {
            error: OpenAiErrorBody {
                message: "bad input",
                error_type: "invalid_request_error",
                param: Some(Some("input")),
                code: None,
            },
        };
        assert_eq!(
            decode(&named_param.to_json_bytes()),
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
        let without_id = AnthropicErrorEnvelope {
            error: AnthropicErrorBody {
                error_type: "api_error",
                message: "LLM unavailable",
            },
            request_id: None,
        };
        assert_eq!(
            decode(&without_id.to_json_bytes()),
            json!({
                "type": "error",
                "error": {
                    "type": "api_error",
                    "message": "LLM unavailable"
                }
            })
        );

        let with_id = AnthropicErrorEnvelope {
            error: AnthropicErrorBody {
                error_type: "rate_limit_error",
                message: "slow down",
            },
            request_id: Some("req_123"),
        };
        assert_eq!(
            decode(&with_id.to_json_bytes()),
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
