use std::collections::BTreeMap;

use serde_json::{Value, json, value::RawValue};

use super::{RequestPayload, ResponseTextConfig, UnsupportedParameterError};
use crate::types::ReasoningEffortLevel;
use crate::types::io::input::ResolvedFiles;
use crate::types::io::{CompactionItem, InputItem};
use crate::types::model_capabilities::{InputModalities, ModelCapabilities, ModelOverride, SupportedReasoningLevels};

#[test]
fn image_admission_requires_an_explicit_restriction_and_checks_carried_tool_outputs() {
    for input in [
        json!([{"role":"user", "content":[{"type":"input_image", "image_url":"https://example.com/image.png"}]}]),
        json!([{"role":"user", "content":[{"type":"input_image", "file_id":"file_image"}]}]),
        json!([{"type":"function_call_output", "call_id":"call_image", "output":[{"type":"input_image", "image_url":"https://example.com/image.png"}]}]),
        json!([{"type":"custom_tool_call_output", "call_id":"call_image", "output":[{"type":"input_image", "image_url":"https://example.com/image.png"}]}]),
    ] {
        let request: RequestPayload = serde_json::from_value(json!({"model":"test", "input":input})).unwrap();
        let carried =
            CompactionItem::carrying(None, "summary".into(), Vec::<InputItem>::from(request.input.clone())).unwrap();
        let compacted = RequestPayload {
            input: vec![InputItem::Compaction(carried)].into(),
            ..Default::default()
        };
        for request in [&request, &compacted] {
            assert_eq!(request.ensure_supported_parameters(None, false), Ok(()));
            for input_modalities in [None, Some(InputModalities::Text), Some(InputModalities::TextAndImage)] {
                let model = ModelOverride {
                    input_modalities,
                    ..Default::default()
                };
                let result = request.ensure_supported_parameters(Some(&model), false);
                if input_modalities == Some(InputModalities::Text) {
                    let error = result.unwrap_err();
                    assert_eq!(error, UnsupportedParameterError::ImageInput);
                    assert_eq!((error.param(), error.code()), ("input", "unsupported_value"));
                } else {
                    assert_eq!(result, Ok(()));
                }
            }
        }
    }
    let text_only = ModelOverride {
        input_modalities: Some(InputModalities::Text),
        ..Default::default()
    };
    for input in [
        json!("hello"),
        json!([{"role":"user", "content":[{"type":"input_text", "text":"hello"}]}]),
    ] {
        let request: RequestPayload = serde_json::from_value(json!({"model":"test", "input":input})).unwrap();
        assert_eq!(request.ensure_supported_parameters(Some(&text_only), false), Ok(()));
    }
}

#[test]
fn typed_top_logprobs_survives_mapping_round_trip_and_upstream_serialization() {
    for value in [
        None,
        Some(Value::Null),
        Some(json!(-1)),
        Some(json!(0)),
        Some(json!(21)),
    ] {
        let mut wire = json!({"model": "test", "input": "hello"});
        if let Some(value) = &value {
            wire["top_logprobs"] = value.clone();
        }
        let raw: RequestPayload<RawValue> = serde_json::from_value(wire).unwrap();
        let request = raw
            .try_map_text(|text| serde_json::from_str::<ResponseTextConfig>(text.get()).map(Box::new))
            .unwrap();
        assert!(!request.extra.contains_key("top_logprobs"));
        let restored: RequestPayload = serde_json::from_str(&serde_json::to_string(&request).unwrap()).unwrap();
        assert_eq!(request.top_logprobs, restored.top_logprobs);
        for stream in [false, true] {
            let body = serde_json::to_string(&restored.to_upstream_request(stream, &ResolvedFiles::default()).unwrap())
                .unwrap();
            assert_eq!(body.matches("\"top_logprobs\":").count(), usize::from(value.is_some()));
            let upstream: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(upstream.get("top_logprobs"), value.as_ref());
        }
    }
}

#[test]
fn typed_penalties_survive_mapping_round_trip_and_upstream_serialization() {
    let wire = json!({"model": "test", "input": "hello", "presence_penalty": 0.5, "frequency_penalty": -0.25});
    let raw: RequestPayload<RawValue> = serde_json::from_value(wire.clone()).unwrap();
    let request = raw
        .try_map_text(|text| serde_json::from_str::<ResponseTextConfig>(text.get()).map(Box::new))
        .unwrap();
    assert!(request.extra.is_empty());
    let restored: RequestPayload = serde_json::from_str(&serde_json::to_string(&request).unwrap()).unwrap();
    let upstream =
        serde_json::to_value(restored.to_upstream_request(false, &ResolvedFiles::default()).unwrap()).unwrap();
    for field in ["presence_penalty", "frequency_penalty"] {
        assert_eq!(upstream[field], wire[field], "{field}");
        let mut malformed = wire.clone();
        malformed[field] = json!("0.5");
        assert!(serde_json::from_value::<RequestPayload>(malformed).is_err(), "{field}");
    }
}

#[test]
fn display_defaults_do_not_restrict_requests_but_explicit_reasoning_levels_do() {
    let caps = ModelCapabilities::new(BTreeMap::from([(
        "configured".to_owned(),
        ModelOverride {
            supported_reasoning_levels: Some(SupportedReasoningLevels::try_new(&[ReasoningEffortLevel::Low]).unwrap()),
            ..Default::default()
        },
    )]));
    for model in ["configured", "unconfigured"] {
        for effort in ["none", "minimal", "low", "max"] {
            let request: RequestPayload = serde_json::from_value(json!({
                "model": model, "input": "hello", "reasoning": {"effort": effort}
            }))
            .unwrap();
            let result = request.ensure_supported_parameters(caps.for_model(model), false);
            if model == "configured" && effort != "low" {
                assert_eq!(result, Err(UnsupportedParameterError::ReasoningEffort));
            } else {
                assert_eq!(result, Ok(()));
            }
        }
    }
    assert!(
        !caps
            .resolve_reasoning_levels("unconfigured")
            .contains(&ReasoningEffortLevel::None)
    );
}

#[test]
fn model_cache_override_takes_precedence_in_both_directions() {
    let request: RequestPayload = serde_json::from_value(json!({
        "model": "test", "input": "hello", "prompt_cache_options": {"mode": "explicit"}
    }))
    .unwrap();
    for deployment in [false, true] {
        for override_value in [None, Some(false), Some(true)] {
            let model = ModelOverride {
                prompt_cache_options_supported: override_value,
                ..Default::default()
            };
            let result = request.ensure_supported_parameters(Some(&model), deployment);
            assert_eq!(result.is_ok(), override_value.unwrap_or(deployment));
            if let Err(error) = result {
                assert_eq!(
                    (error.param(), error.code()),
                    ("prompt_cache_options", "unsupported_parameter")
                );
            }
        }
    }
}

#[test]
fn logprobs_policy_preserves_null_but_rejects_explicit_zero_and_include() {
    let model = ModelOverride {
        logprobs_supported: Some(false),
        ..Default::default()
    };
    for (fields, expected) in [
        (json!({}), None),
        (json!({"top_logprobs": null}), None),
        (json!({"top_logprobs": 0}), Some(UnsupportedParameterError::TopLogprobs)),
        (
            json!({"include": ["message.output_text.logprobs"]}),
            Some(UnsupportedParameterError::LogprobsInclude),
        ),
    ] {
        let mut wire = json!({"model": "test", "input": "hello"});
        wire.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        let request: RequestPayload = serde_json::from_value(wire).unwrap();
        assert_eq!(request.ensure_supported_parameters(Some(&model), false).err(), expected);
    }
}
