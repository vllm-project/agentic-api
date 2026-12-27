use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{PromptCacheOptions, RequestPayload, ResponseTextConfig, ResponseTextFormat};
use crate::types::conversations::ConversationMetadata;
use crate::types::io::ToolChoice;
use crate::types::tools::ResponsesTool;

#[allow(clippy::ref_option)] // serde's serialize_with passes a reference to the field.
pub(super) fn serialize_response_tools<S>(tools: &Option<Vec<ResponsesTool>>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    tools.as_deref().unwrap_or_default().serialize(serializer)
}

#[allow(clippy::ref_option)] // serde's serialize_with passes a reference to the field.
pub(super) fn serialize_response_tool_choice<S>(choice: &Option<ToolChoice>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    choice.as_ref().unwrap_or(&ToolChoice::Auto).serialize(serializer)
}

#[allow(clippy::ref_option)] // serde's serialize_with passes a reference to the field.
pub(super) fn serialize_response_service_tier<S>(tier: &Option<String>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(tier.as_deref().unwrap_or("default"))
}

/// Standard response fields required by the Open Responses resource schema.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(default)]
pub struct StandardResponseFields {
    pub completed_at: Option<i64>,
    pub truncation: String,
    pub parallel_tool_calls: bool,
    pub text: ResponseTextConfig,
    #[serde(flatten, serialize_with = "ResponseSampling::serialize_with_defaults")]
    pub sampling: ResponseSampling,
    pub reasoning: Option<ResponseReasoning>,
    pub max_output_tokens: Option<u32>,
    #[serde(default = "default_stored_response")]
    pub store: bool,
    pub background: bool,
    pub metadata: ConversationMetadata,
    pub safety_identifier: Option<String>,
    pub prompt_cache_key: Option<String>,
    /// Current request settings, echoed consistently across response lifecycle and storage.
    pub prompt_cache_options: Option<PromptCacheOptions>,
}

/// The sampling values of a response. Only the upstream knows the served model's own defaults, so a value it reports
/// comes first, then the request's. `None` means neither has one; a response then shows the API default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(default)]
pub struct ResponseSampling {
    pub top_p: Option<f64>,
    pub presence_penalty: Option<f64>,
    pub frequency_penalty: Option<f64>,
    pub top_logprobs: Option<i64>,
    pub temperature: Option<f64>,
}

impl ResponseSampling {
    const API_DEFAULTS: Self = Self {
        top_p: Some(1.0),
        presence_penalty: Some(0.0),
        frequency_penalty: Some(0.0),
        top_logprobs: Some(0),
        temperature: Some(1.0),
    };

    /// The values an upstream response object reports, in a complete body or a lifecycle event.
    pub(crate) fn reported(response: &Map<String, Value>) -> Self {
        Self::deserialize(response).unwrap_or_default()
    }

    /// Fills the values missing here from `other`.
    #[must_use]
    pub(crate) fn or(self, other: Self) -> Self {
        Self {
            top_p: self.top_p.or(other.top_p),
            presence_penalty: self.presence_penalty.or(other.presence_penalty),
            frequency_penalty: self.frequency_penalty.or(other.frequency_penalty),
            top_logprobs: self.top_logprobs.or(other.top_logprobs),
            temperature: self.temperature.or(other.temperature),
        }
    }

    fn serialize_with_defaults<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.or(Self::API_DEFAULTS).serialize(serializer)
    }
}

impl From<&RequestPayload> for ResponseSampling {
    fn from(request: &RequestPayload) -> Self {
        // The penalties are not modeled on the request; they reach the upstream as provider extensions.
        let extension = |name| request.extra.get(name).and_then(Value::as_f64);
        Self {
            top_p: request.top_p,
            presence_penalty: extension("presence_penalty"),
            frequency_penalty: extension("frequency_penalty"),
            top_logprobs: request.top_logprobs.as_ref().copied(),
            temperature: request.temperature,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ResponseReasoning {
    pub effort: Option<String>,
    pub summary: Option<String>,
}

impl Default for StandardResponseFields {
    fn default() -> Self {
        Self {
            completed_at: None,
            truncation: "disabled".into(),
            parallel_tool_calls: false,
            text: ResponseTextConfig {
                format: Some(ResponseTextFormat::Text { extra: Map::new() }),
                verbosity: None,
                extra: Map::new(),
            },
            sampling: ResponseSampling::default(),
            reasoning: None,
            max_output_tokens: None,
            store: false,
            background: false,
            metadata: ConversationMetadata::new(),
            safety_identifier: None,
            prompt_cache_key: None,
            prompt_cache_options: None,
        }
    }
}

fn default_stored_response() -> bool {
    true
}

impl StandardResponseFields {
    pub(crate) fn apply_request(&mut self, request: &RequestPayload) {
        self.store = request.store;
        self.truncation = request.truncation.clone().unwrap_or_else(|| "disabled".to_owned());
        self.parallel_tool_calls = request.parallel_tool_calls.unwrap_or(false);
        if let Some(text) = request.text.as_deref() {
            self.text = text.clone();
            if self.text.format.is_none() {
                self.text.format = Some(ResponseTextFormat::Text { extra: Map::new() });
            }
        }
        self.sampling = self.sampling.or(request.into());
        self.max_output_tokens = request.max_output_tokens;
        self.reasoning = request.reasoning.as_deref().map(|reasoning| ResponseReasoning {
            effort: reasoning.effort.map(|effort| effort.as_str().to_owned()),
            summary: reasoning.summary.clone(),
        });
        self.metadata = request.metadata.clone().unwrap_or_default();
        self.safety_identifier.clone_from(&request.safety_identifier);
        self.prompt_cache_key.clone_from(&request.prompt_cache_key);
        self.prompt_cache_options = request.prompt_cache_options;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn sampling_prefers_the_upstream_value_then_the_request_then_the_api_default() {
        let reported = json!({"temperature": 0.6, "presence_penalty": null, "top_logprobs": -1});
        let mut fields = StandardResponseFields {
            sampling: ResponseSampling::reported(reported.as_object().unwrap()),
            ..StandardResponseFields::default()
        };
        let request: RequestPayload = serde_json::from_value(json!({
            "model": "test", "input": "hi", "temperature": 0.3, "presence_penalty": 0.5, "top_logprobs": 2
        }))
        .unwrap();
        // A response's identity is stamped more than once.
        for _ in 0..2 {
            fields.apply_request(&request);
        }
        let serialized = serde_json::to_value(&fields).unwrap();
        for (field, expected) in [
            ("temperature", json!(0.6)),
            ("top_logprobs", json!(-1)),
            ("presence_penalty", json!(0.5)),
            ("top_p", json!(1.0)),
            ("frequency_penalty", json!(0.0)),
        ] {
            assert_eq!(serialized[field], expected, "{field}");
        }
        let stored: StandardResponseFields = serde_json::from_value(serialized.clone()).unwrap();
        assert_eq!(serde_json::to_value(stored).unwrap(), serialized);
    }

    #[test]
    fn safety_identifier_is_echoed_from_the_request_and_cleared_when_absent() {
        let mut fields = StandardResponseFields::default();
        let request = RequestPayload {
            safety_identifier: Some("end-user-1234".to_owned()),
            ..Default::default()
        };
        fields.apply_request(&request);
        let serialized = serde_json::to_value(&fields).unwrap();
        assert_eq!(serialized["safety_identifier"], "end-user-1234");

        fields.apply_request(&RequestPayload::default());
        let serialized = serde_json::to_value(&fields).unwrap();
        assert!(serialized["safety_identifier"].is_null());
    }

    #[test]
    fn legacy_snapshot_defaults_and_current_request_options_round_trip() {
        let mut fields: StandardResponseFields = serde_json::from_str("{}").unwrap();
        assert!(fields.prompt_cache_options.is_none());
        assert_eq!(serde_json::to_value(&fields).unwrap()["temperature"], 1.0);
        let request = RequestPayload {
            prompt_cache_options: Some(PromptCacheOptions::default()),
            ..Default::default()
        };
        fields.apply_request(&request);
        let serialized = serde_json::to_value(&fields).unwrap();
        assert_eq!(serialized["prompt_cache_options"], serde_json::json!({}));
        let restored: StandardResponseFields = serde_json::from_value(serialized).unwrap();
        assert_eq!(restored.prompt_cache_options, request.prompt_cache_options);
        fields.apply_request(&RequestPayload::default());
        assert!(fields.prompt_cache_options.is_none());
    }
}
