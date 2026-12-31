//! Typed gateway parameter checks and opt-in model capability restrictions.
//!
//! Wire decoding validates field shapes. Admission rejects unsupported gateway features and
//! explicitly configured model restrictions before history lookup or inference. Unconfigured
//! model capabilities remain upstream-owned, independently of catalog display defaults.
//! The HTTP background driver takes `background: true` before admission; every other entry
//! point still rejects it.

use serde::{Deserialize, Deserializer};
use serde_json::Value;

use super::max_tool_calls::WireJson;
use super::{JsonKind, RequestPayload};
use crate::types::io::ItemInclude;
use crate::types::model_capabilities::ModelOverride;
use crate::types::tools::{McpApprovalMode, McpApprovalPolicy, ResponsesTool};

/// Request parameter name for background execution.
pub const BACKGROUND_PARAM: &str = "background";
/// Request parameter name for background execution options, such as the completion window.
pub const BACKGROUND_OPTIONS_PARAM: &str = "background_options";
/// Request parameter name for a reusable prompt reference.
pub const PROMPT_PARAM: &str = "prompt";
/// vLLM extension that renders a client-supplied item history before `input`.
const PREVIOUS_INPUT_MESSAGES_PARAM: &str = "previous_input_messages";
/// vLLM extension that returns the rendered upstream messages in the response.
const ENABLE_RESPONSE_MESSAGES_PARAM: &str = "enable_response_messages";
/// Responses Programmatic Tool Calling declaration. Its execution ownership is not
/// established yet, so the gateway rejects it instead of forwarding it unexamined.
const PROGRAMMATIC_TOOL_CALLING_PARAM: &str = "programmatic_tool_calling";

/// A request member recognized only to be rejected: any JSON value
/// deserializes, and none of it is retained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RejectedValue;

impl<'de> Deserialize<'de> for RejectedValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        serde::de::IgnoredAny::deserialize(deserializer).map(|_| Self)
    }
}

/// `background` exactly as the client sent it; `null` is the surrounding `Option`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Background(WireBackground);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WireBackground {
    Boolean(bool),
    Other(JsonKind),
}

impl<'de> Deserialize<'de> for Background {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        WireJson::deserialize(deserializer).map(|json| {
            Self(match json {
                WireJson::Boolean(value) => WireBackground::Boolean(value),
                other => WireBackground::Other(other.kind()),
            })
        })
    }
}

/// A recognized request member this gateway cannot honour, or a `background`
/// that is not a boolean.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UnsupportedParameterError {
    #[error("Unknown parameter: '{0}'.")]
    UnknownParameter(&'static str),
    #[error("background mode is only supported by HTTP POST /v1/responses; omit `background` or set it to false")]
    BackgroundMode,
    #[error("Invalid type for 'background': expected a boolean, but got {0} instead.")]
    BackgroundType(JsonKind),
    #[error(
        "background_options is not supported; omit it, and a background response runs at once, as with the default `soonest` completion window"
    )]
    BackgroundOptions,
    #[error("reusable prompt templates are not supported; send `instructions` and `input` instead of `prompt`")]
    PromptTemplate,
    #[error("image input is not supported by the configured model policy")]
    ImageInput,
    #[error("temperature is not supported by the configured model policy")]
    Temperature,
    #[error("top_p is not supported by the configured model policy")]
    TopP,
    #[error("top_logprobs is not supported by the configured model policy")]
    TopLogprobs,
    #[error("message.output_text.logprobs in include is not supported by the configured model policy")]
    LogprobsInclude,
    #[error("reasoning.effort is not supported by the configured model policy")]
    ReasoningEffort,
    #[error("service_tier is not supported by the configured model policy")]
    ServiceTier,
    #[error("prompt_cache_retention is not supported by the configured model policy")]
    PromptCacheRetention,
    #[error(
        "prompt_cache_options is not enabled for this model; verify the upstream mode/TTL contract before enabling models.<id>.prompt_cache_options_supported or responses.prompt_cache_options_supported"
    )]
    PromptCacheOptions,
    #[error("top_logprobs must use its typed request field, not extra")]
    TopLogprobsExtension,
    #[error(
        "previous_input_messages is not supported; send earlier turns as `input` items, or continue with `previous_response_id` or `conversation`"
    )]
    PreviousInputMessages,
    #[error("enable_response_messages is not supported; the gateway does not return upstream input or output messages")]
    EnableResponseMessages,
    #[error(
        "programmatic_tool_calling is not supported; the gateway does not yet define execution ownership for programmatic calls"
    )]
    ProgrammaticToolCalling,
    #[error(
        "mcp_approval_response is not supported with stream or multi_agent; answer in a non-streaming, single-agent request"
    )]
    McpApprovalResponse,
    #[error(
        "MCP require_approval 'always' is not supported with stream or multi_agent; use a non-streaming, single-agent request"
    )]
    McpApprovalRequired,
}

impl UnsupportedParameterError {
    /// The offending request parameter.
    #[must_use]
    pub const fn param(self) -> &'static str {
        match self {
            Self::UnknownParameter(param) => param,
            Self::BackgroundMode | Self::BackgroundType(_) => BACKGROUND_PARAM,
            Self::BackgroundOptions => BACKGROUND_OPTIONS_PARAM,
            Self::PromptTemplate => PROMPT_PARAM,
            Self::ImageInput | Self::McpApprovalResponse => "input",
            Self::McpApprovalRequired => "tools",
            Self::Temperature => "temperature",
            Self::TopP => "top_p",
            Self::TopLogprobs | Self::TopLogprobsExtension => "top_logprobs",
            Self::LogprobsInclude => "include",
            Self::ReasoningEffort => "reasoning.effort",
            Self::ServiceTier => "service_tier",
            Self::PromptCacheRetention => "prompt_cache_retention",
            Self::PromptCacheOptions => "prompt_cache_options",
            Self::PreviousInputMessages => PREVIOUS_INPUT_MESSAGES_PARAM,
            Self::EnableResponseMessages => ENABLE_RESPONSE_MESSAGES_PARAM,
            Self::ProgrammaticToolCalling => PROGRAMMATIC_TOOL_CALLING_PARAM,
        }
    }

    /// Machine-readable error code for the API error envelope.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::UnknownParameter(_) => "unknown_parameter",
            Self::BackgroundMode
            | Self::ImageInput
            | Self::Temperature
            | Self::TopP
            | Self::TopLogprobs
            | Self::LogprobsInclude
            | Self::ReasoningEffort
            | Self::ServiceTier
            | Self::PromptCacheRetention
            | Self::TopLogprobsExtension
            | Self::McpApprovalResponse
            | Self::McpApprovalRequired => "unsupported_value",
            Self::BackgroundType(_) => "invalid_type",
            Self::BackgroundOptions
            | Self::PromptTemplate
            | Self::PromptCacheOptions
            | Self::PreviousInputMessages
            | Self::EnableResponseMessages
            | Self::ProgrammaticToolCalling => "unsupported_parameter",
        }
    }
}

impl RequestPayload {
    pub(crate) fn validate_modeled_extensions(&self) -> Result<(), UnsupportedParameterError> {
        if self.extra.contains_key("session_id") {
            return Err(UnsupportedParameterError::UnknownParameter("session_id"));
        }
        if self.extra.contains_key("top_logprobs") {
            return Err(UnsupportedParameterError::TopLogprobsExtension);
        }
        // Rehydration builds the item history and the gateway assembles the response, so forwarding
        // these vLLM extensions would add a second item history upstream or drop the requested messages.
        if self
            .extra
            .get(PREVIOUS_INPUT_MESSAGES_PARAM)
            .is_some_and(|value| !value.is_null() && value.as_array().is_none_or(|messages| !messages.is_empty()))
        {
            return Err(UnsupportedParameterError::PreviousInputMessages);
        }
        if self
            .extra
            .get(ENABLE_RESPONSE_MESSAGES_PARAM)
            .is_some_and(|value| !matches!(value, Value::Null | Value::Bool(false)))
        {
            return Err(UnsupportedParameterError::EnableResponseMessages);
        }
        if self
            .extra
            .get(PROGRAMMATIC_TOOL_CALLING_PARAM)
            .is_some_and(|value| !value.is_null())
        {
            return Err(UnsupportedParameterError::ProgrammaticToolCalling);
        }
        Ok(())
    }

    /// Whether the response can end with an `mcp_approval_request` and a request can answer one: so far in
    /// non-streaming, single-agent requests.
    #[must_use]
    pub fn supports_mcp_approval(&self) -> bool {
        !self.stream && !self.multi_agent_enabled()
    }

    /// Takes `background: true` for the driver that runs it. Any other value
    /// stays for [`Self::ensure_supported_parameters`] to judge.
    pub fn take_background(&mut self) -> bool {
        let requested = matches!(self.background, Some(Background(WireBackground::Boolean(true))));
        if requested {
            self.background = None;
        }
        requested
    }

    /// Rejects request members typed execution recognizes but cannot honour.
    ///
    /// # Errors
    ///
    /// Returns a typed error for unsupported gateway parameters or explicit model restrictions.
    /// Only the configured override restricts model parameters; catalog display defaults do not.
    /// The deployment cache-options setting is used when the model has no override for it.
    pub fn ensure_supported_parameters(
        &self,
        model: Option<&ModelOverride>,
        prompt_cache_options_supported: bool,
    ) -> Result<(), UnsupportedParameterError> {
        self.validate_modeled_extensions()?;
        let cache_supported = model
            .and_then(|model| model.prompt_cache_options_supported)
            .unwrap_or(prompt_cache_options_supported);
        if self.prompt_cache_options.is_some() && !cache_supported {
            return Err(UnsupportedParameterError::PromptCacheOptions);
        }
        if let Some(model) = model {
            if model
                .input_modalities
                .is_some_and(|modalities| !modalities.supports_image())
                && self.input.has_image_input()
            {
                return Err(UnsupportedParameterError::ImageInput);
            }
            if model.sampling_supported == Some(false) {
                if self.temperature.is_some() {
                    return Err(UnsupportedParameterError::Temperature);
                }
                if self.top_p.is_some() {
                    return Err(UnsupportedParameterError::TopP);
                }
            }
            if model.logprobs_supported == Some(false) {
                if self.top_logprobs.as_ref().is_some() {
                    return Err(UnsupportedParameterError::TopLogprobs);
                }
                if self
                    .include
                    .iter()
                    .flatten()
                    .any(|field| matches!(field.parse(), Ok(ItemInclude::MessageOutputTextLogprobs)))
                {
                    return Err(UnsupportedParameterError::LogprobsInclude);
                }
            }
            if let Some((effort, allowed)) = self
                .reasoning
                .as_ref()
                .and_then(|reasoning| reasoning.effort)
                .zip(model.supported_reasoning_levels.as_ref())
                && !allowed.as_slice().contains(&effort)
            {
                return Err(UnsupportedParameterError::ReasoningEffort);
            }
            if let Some((tier, allowed)) = self.service_tier.zip(model.service_tiers.as_ref())
                && !allowed.contains(&tier)
            {
                return Err(UnsupportedParameterError::ServiceTier);
            }
            if model.prompt_cache_retention_supported == Some(false) && self.prompt_cache_retention.is_some() {
                return Err(UnsupportedParameterError::PromptCacheRetention);
            }
        }
        match self.background {
            Some(Background(WireBackground::Boolean(true))) => {
                return Err(UnsupportedParameterError::BackgroundMode);
            }
            Some(Background(WireBackground::Other(kind))) => {
                return Err(UnsupportedParameterError::BackgroundType(kind));
            }
            Some(Background(WireBackground::Boolean(false))) | None => {}
        }
        if self.background_options.is_some() {
            return Err(UnsupportedParameterError::BackgroundOptions);
        }
        if self.prompt.is_some() {
            return Err(UnsupportedParameterError::PromptTemplate);
        }
        if !self.supports_mcp_approval() {
            if self.input.has_mcp_approval_response() {
                return Err(UnsupportedParameterError::McpApprovalResponse);
            }
            // A filter that gates some of a server's tools is checked once they are discovered.
            let always = Some(McpApprovalPolicy::Mode(McpApprovalMode::Always));
            if self
                .tools
                .iter()
                .flatten()
                .any(|tool| matches!(tool, ResponsesTool::Mcp(server) if server.require_approval == always))
            {
                return Err(UnsupportedParameterError::McpApprovalRequired);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::value::RawValue;
    use serde_json::{Value, json};

    use super::*;

    fn parse(extra: &Value) -> RequestPayload {
        let mut body = json!({"model": "m", "input": "hi"});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        serde_json::from_value(body).unwrap()
    }

    #[test]
    fn defaults_and_explicit_defaults_are_supported() {
        for extra in [
            json!({}),
            json!({"background": null}),
            json!({"background": false}),
            json!({"background_options": null}),
            json!({"prompt": null}),
            json!({"previous_input_messages": null}),
            json!({"previous_input_messages": []}),
            json!({"enable_response_messages": null}),
            json!({"enable_response_messages": false}),
        ] {
            assert_eq!(
                parse(&extra).ensure_supported_parameters(None, false),
                Ok(()),
                "{extra}"
            );
        }
    }

    #[test]
    fn background_options_are_an_unsupported_parameter_and_never_forwarded() {
        for options in [
            json!({"completion_window": "soonest"}),
            json!({"completion_window": "2h", "continuation_id": "batch-1"}),
            json!({}),
            json!("8h"),
        ] {
            for background in [json!(true), json!(false)] {
                let mut payload = parse(&json!({"background": background, "background_options": options}));
                payload.take_background();
                let error = payload.ensure_supported_parameters(None, false).unwrap_err();
                assert_eq!(error, UnsupportedParameterError::BackgroundOptions, "{options}");
                assert_eq!(
                    (error.param(), error.code()),
                    ("background_options", "unsupported_parameter"),
                    "{options}"
                );
            }
        }
        for options in [json!(null), json!({"completion_window": "2h"})] {
            let payload = parse(&json!({"background_options": options}));
            assert!(!payload.extra.contains_key("background_options"), "{options}");
            let serialized = serde_json::to_value(&payload).unwrap();
            assert!(
                serialized.get("background_options").is_none(),
                "{options}: {serialized}"
            );
        }
    }

    #[test]
    fn vllm_history_and_message_extensions_are_unsupported_parameters() {
        for (extra, expected, param) in [
            (
                json!({"previous_input_messages": [{"role": "user", "content": "My name is Zedoriah."}]}),
                UnsupportedParameterError::PreviousInputMessages,
                "previous_input_messages",
            ),
            (
                json!({"previous_input_messages": "history"}),
                UnsupportedParameterError::PreviousInputMessages,
                "previous_input_messages",
            ),
            (
                json!({"enable_response_messages": true}),
                UnsupportedParameterError::EnableResponseMessages,
                "enable_response_messages",
            ),
        ] {
            let error = parse(&extra).ensure_supported_parameters(None, false).unwrap_err();
            assert_eq!(error, expected, "{extra}");
            assert_eq!(
                (error.param(), error.code()),
                (param, "unsupported_parameter"),
                "{extra}"
            );
        }
    }

    #[test]
    fn background_true_is_an_unsupported_value() {
        let extra = json!({"background": true});
        let error = parse(&extra).ensure_supported_parameters(None, false).unwrap_err();
        assert_eq!(error, UnsupportedParameterError::BackgroundMode);
        assert_eq!((error.param(), error.code()), ("background", "unsupported_value"));
    }

    #[test]
    fn a_non_boolean_background_is_an_invalid_type() {
        for (value, kind) in [
            (json!(0), JsonKind::Integer),
            (json!(-1), JsonKind::Integer),
            (json!(0.5), JsonKind::Decimal),
            (json!("false"), JsonKind::String),
            (json!({}), JsonKind::Object),
            (json!([true]), JsonKind::Array),
        ] {
            let error = parse(&json!({"background": value}))
                .ensure_supported_parameters(None, false)
                .unwrap_err();
            assert_eq!(error, UnsupportedParameterError::BackgroundType(kind), "{value}");
            assert_eq!((error.param(), error.code()), ("background", "invalid_type"));
        }
        assert_eq!(
            UnsupportedParameterError::BackgroundType(JsonKind::String).to_string(),
            "Invalid type for 'background': expected a boolean, but got a string instead."
        );
    }

    #[test]
    fn any_prompt_reference_is_an_unsupported_parameter() {
        for prompt in [json!({"id": "pmpt_1", "version": "2"}), json!("x"), json!([])] {
            let extra = json!({"prompt": prompt});
            let error = parse(&extra).ensure_supported_parameters(None, false).unwrap_err();
            assert_eq!(error, UnsupportedParameterError::PromptTemplate, "{prompt}");
            assert_eq!((error.param(), error.code()), ("prompt", "unsupported_parameter"));
        }
    }

    #[test]
    fn background_is_checked_before_prompt() {
        let extra = json!({"background": true, "prompt": {"id": "pmpt_1"}});
        assert_eq!(
            parse(&extra).ensure_supported_parameters(None, false),
            Err(UnsupportedParameterError::BackgroundMode)
        );
    }

    /// The HTTP route parses each request before choosing direct pass-through,
    /// which forwards the original body: no value of these members may fail
    /// that parse.
    #[test]
    fn the_routing_payload_parses_every_value_it_passes_through() {
        for extra in [
            json!({"background": true}),
            json!({"background": false}),
            json!({"background": null}),
            json!({"background": 0}),
            json!({"background": "false"}),
            json!({"background": {}}),
            json!({"background": [1]}),
            json!({"background": 0.5}),
            json!({"prompt": {"id": "pmpt_1", "version": "2"}}),
            json!({"prompt": "x"}),
            json!({"prompt": []}),
            json!({"prompt": null}),
        ] {
            let mut body = json!({"model": "m", "input": "hi", "text": {"format": {"type": "text"}}});
            body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            let parsed = serde_json::from_str::<RequestPayload<RawValue>>(&body.to_string());
            assert!(parsed.is_ok(), "{extra}: {parsed:?}");
        }
    }

    #[test]
    fn rejected_members_are_never_serialized() {
        let payload = parse(&json!({"background": false, "prompt": {"id": "pmpt_1"}}));
        let stored = serde_json::to_value(&payload).unwrap();
        assert!(stored.get("background").is_none(), "{stored}");
        assert!(stored.get("prompt").is_none(), "{stored}");
    }
}
