//! Gateway forwarding contracts, independent of whether a particular engine honors the hints.
use std::collections::{BTreeMap, HashMap};

use agentic_core::executor::{rehydrate, upstream_request};
use agentic_core::test_support::TestContext;
use agentic_core::types::model_capabilities::{ModelCapabilities, ModelOverride};
use agentic_core::types::request_response::{
    RequestPayload, ResponseTextConfig, ServingHintsBackend, UnsupportedParameterError,
};
use agentic_core::types::serving_policy::{ServingHintPolicy, ServingLifecycleState};
use serde_json::{Value, json, value::RawValue};

#[tokio::test]
async fn lifecycle_timings_drive_provider_projections_and_preserve_caller_priority() {
    for backend in [
        ServingHintsBackend::Vllm,
        ServingHintsBackend::VllmKvHints,
        ServingHintsBackend::Dynamo,
    ] {
        for policy in [ServingHintPolicy::Baseline, ServingHintPolicy::Lifecycle] {
            let capabilities = ModelCapabilities::new(BTreeMap::from([(
                "test".into(),
                ModelOverride {
                    serving_hints_backend: Some(backend),
                    serving_hint_policy: Some(policy),
                    tool_request_priority: Some(80),
                    ..Default::default()
                },
            )]));
            let exec = TestContext::new("http://127.0.0.1:1")
                .model_capabilities(capabilities)
                .build()
                .await;
            for explicit in [None, Some(i32::MIN), Some(0), Some(65)] {
                let mut ctx = rehydrate(
                    serde_json::from_value(json!({"model":"test", "input":"hi",
                        "store":false, "priority":explicit, "tools":[{"type":"function","name":"probe"}]
                    }))
                    .unwrap(),
                    &exec,
                    None,
                )
                .await
                .unwrap();
                let mut priorities = Vec::new();
                for wait in [1_000, 60_000] {
                    ctx.serving_lifecycle = Some(ServingLifecycleState {
                        observed_tool_wait_ms: Some(wait),
                        tool_wait_samples: 1,
                        ..Default::default()
                    });
                    let sent: Value =
                        serde_json::from_str(&upstream_request(&exec, &ctx, false, None, None).await.unwrap()).unwrap();
                    let priority = if backend == ServingHintsBackend::Dynamo {
                        sent["nvext"]["agent_hints"]["priority"].as_i64().unwrap()
                    } else {
                        sent["priority"].as_i64().unwrap()
                    };
                    priorities.push(priority);
                    assert!(sent.get("retention_duration_ms").is_none());
                    assert!(sent.get("work_hint").is_none());
                    if backend == ServingHintsBackend::VllmKvHints
                        && policy == ServingHintPolicy::Lifecycle
                        && explicit.is_none()
                    {
                        let hint = &sent["kv_hints"]["actions"][0];
                        assert_eq!(sent["kv_hints"]["protocol_version"], "0.1");
                        assert_eq!(sent["kv_hints"]["message_id"], ctx.response_id);
                        assert_eq!(sent["session_id"], ctx.response_id);
                        assert_eq!(hint["action_type"], "vllm.set_priority");
                        assert_eq!(hint["action_version"], "1.0");
                        assert_eq!(hint["payload"]["priority"], -priority);
                        assert!((1..=100).contains(&(-priority)));
                        assert_eq!(hint["payload"]["ttl_unit"], "ms");
                        assert_eq!(hint["payload"]["ttl_value"], (wait * 2).min(60_000));
                        assert_eq!(hint["payload"]["apply_at"], "completion");
                        assert_eq!(hint["payload"]["location"], "GPU");
                        assert_eq!(
                            hint["payload"]["blocks"],
                            json!({"type":"token_range", "start":0, "end":null})
                        );
                    } else {
                        assert!(sent.get("kv_hints").is_none());
                    }
                    if let Some(explicit) = explicit {
                        assert_eq!(priority, i64::from(explicit));
                    }
                }
                if explicit.is_none() {
                    if policy == ServingHintPolicy::Baseline {
                        assert_eq!(priorities, [0, 0]);
                    } else if matches!(backend, ServingHintsBackend::Vllm | ServingHintsBackend::VllmKvHints) {
                        assert!(priorities[0] < priorities[1]);
                        assert!(priorities.iter().all(|priority| *priority < 0));
                    } else {
                        assert!(priorities[0] > priorities[1]);
                    }
                }
                assert_eq!(ctx.enriched_request.priority, explicit);
            }
        }
    }
}

#[tokio::test]
async fn vllm_retention_preserves_session_salt_and_explicit_envelopes() {
    let capabilities = ModelCapabilities::new(BTreeMap::from([(
        "test".into(),
        ModelOverride {
            serving_hints_backend: Some(ServingHintsBackend::VllmKvHints),
            serving_hint_policy: Some(ServingHintPolicy::Lifecycle),
            ..Default::default()
        },
    )]));
    let exec = TestContext::new("http://127.0.0.1:1")
        .model_capabilities(capabilities)
        .build()
        .await;
    for offers_tools in [false, true] {
        for native in [
            None,
            Some(json!({"protocol_version":"0.1", "message_id":"caller", "actions":[]})),
        ] {
            let mut wire = json!({"model":"test", "input":"hi", "store":false,
                "session_id":"user-session", "cache_salt":"user-salt"});
            if offers_tools {
                wire["tools"] = json!([{"type":"function", "name":"shell"}]);
            }
            if let Some(hints) = &native {
                wire["kv_hints"] = hints.clone();
            }
            let ctx = rehydrate(serde_json::from_value(wire).unwrap(), &exec, None)
                .await
                .unwrap();
            for stream in [false, true] {
                let sent: Value =
                    serde_json::from_str(&upstream_request(&exec, &ctx, stream, None, None).await.unwrap()).unwrap();
                assert_eq!(sent["store"], false);
                assert_eq!(sent["cache_salt"], "user-salt");
                assert_eq!(sent["session_id"], "user-session");
                if let Some(hints) = &native {
                    assert_eq!(&sent["kv_hints"], hints);
                } else if offers_tools {
                    assert_eq!(sent["kv_hints"]["actions"][0]["payload"]["priority"], 50);
                } else {
                    assert!(sent.get("kv_hints").is_none());
                }
            }
            assert!(!ctx.enriched_request.extra.contains_key("kv_hints") || native.is_some());
        }
    }
}

#[test]
fn serving_hints_survive_transport_mapping_and_compaction_settings() {
    let wire = json!({"model":"test", "input":"context", "priority":80,
        "session_id":"tenant/user/session", "cache_salt":"user-a",
        "prompt_cache_options":{"ttl":"30m"}, "nvext":{"agent_hints":{"osl":256}}});
    let raw: RequestPayload<RawValue> = serde_json::from_value(wire.clone()).unwrap();
    let request = raw
        .try_map_text(|text| serde_json::from_str::<ResponseTextConfig>(text.get()).map(Box::new))
        .unwrap();
    assert!(!request.extra.contains_key("priority"));
    assert!(!request.extra.contains_key("session_id"));
    for request in [&request, &request.summary_settings()] {
        for stream in [false, true] {
            let upstream = serde_json::to_value(request.to_upstream_request(stream, &HashMap::new()).unwrap()).unwrap();
            for field in ["priority", "session_id", "cache_salt", "prompt_cache_options", "nvext"] {
                assert_eq!(upstream[field], wire[field], "{field}");
            }
        }
    }
    let upstream = serde_json::to_value(request.to_upstream_request(false, &HashMap::new()).unwrap()).unwrap();
    assert_eq!(
        upstream["nvext"], wire["nvext"],
        "unrelated provider extensions still pass through"
    );
}

#[test]
fn invalid_serving_hint_types_and_duplicate_programmatic_fields_are_rejected() {
    for (field, values) in [
        ("priority", vec![json!(true), json!(1.5), json!("80"), json!(u64::MAX)]),
        ("session_id", vec![json!(12), json!([]), json!({})]),
        (
            "nvext",
            vec![
                json!(12),
                json!([]),
                json!({"agent_hints":{"osl":-1}}),
                json!({"agent_hints":{"priority":2_147_483_648_i64}}),
                json!({"agent_hints":{"speculative_prefill":1}}),
            ],
        ),
    ] {
        for value in values {
            let mut wire = json!({"model":"test", "input":"hi"});
            wire[field] = value;
            assert!(serde_json::from_value::<RequestPayload>(wire).is_err());
        }
        let request = RequestPayload {
            extra: HashMap::from([(field.to_owned(), Value::Null)]),
            ..Default::default()
        };
        assert_eq!(
            request.ensure_supported_parameters(None, false),
            Err(UnsupportedParameterError::ServingHintExtension(field))
        );
        assert!(request.to_upstream_request(false, &HashMap::new()).is_err());
    }
}

#[tokio::test]
async fn dynamo_history_uses_only_the_named_function_available_at_admission() {
    let capabilities = ModelCapabilities::new(BTreeMap::from([(
        "test".into(),
        ModelOverride {
            serving_hints_backend: Some(ServingHintsBackend::Dynamo),
            serving_hint_policy: Some(ServingHintPolicy::HistoryOnly),
            ..Default::default()
        },
    )]));
    let exec = TestContext::new("http://127.0.0.1:1")
        .model_capabilities(capabilities)
        .build()
        .await;
    let named = json!({"type":"function", "name":"probe"});
    for (choice, priority, native, expected) in [
        (named.clone(), None, None, 90),
        (json!({"type":"function", "name":"other"}), None, None, 60),
        (json!("auto"), None, None, 50),
        (json!("none"), None, None, 0),
        (named.clone(), Some(0), None, 0),
        (named.clone(), Some(85), Some(0), 0),
    ] {
        let mut ctx = rehydrate(
            serde_json::from_value(json!({"model":"test", "input":"hi", "store":false,
                "tools":[named, {"type":"function","name":"other"}], "tool_choice":choice,
                "priority":priority, "nvext":{"agent_hints":{"priority":native}}}))
            .unwrap(),
            &exec,
            None,
        )
        .await
        .unwrap();
        ctx.serving_lifecycle = Some(ServingLifecycleState {
            tool_waits: Some(serde_json::from_value(json!({"samples":[["probe",[2500]]]})).unwrap()),
            ..Default::default()
        });
        for stream in [false, true] {
            let sent: Value =
                serde_json::from_str(&upstream_request(&exec, &ctx, stream, None, None).await.unwrap()).unwrap();
            assert_eq!(sent["nvext"]["agent_hints"], json!({"priority":expected}));
            for key in ["priority", "kv_hints", "retention_duration_ms", "prompt_cache_options"] {
                assert!(sent.get(key).is_none());
            }
        }
    }
}

#[tokio::test]
async fn dynamo_maps_common_hints_and_preserves_native_extensions_and_precedence() {
    let capabilities = ModelCapabilities::new(BTreeMap::from([(
        "test".into(),
        ModelOverride {
            tool_request_priority: Some(80),
            serving_hints_backend: Some(ServingHintsBackend::Dynamo),
            ..Default::default()
        },
    )]));
    let exec = TestContext::new("http://127.0.0.1:1")
        .model_capabilities(capabilities)
        .build()
        .await;
    for (top_priority, native_priority, expected) in [(None, None, 80), (Some(0), None, 0), (Some(7), Some(0), 0)] {
        for native_salt in [None, Some(""), Some("native-user")] {
            let wire = json!({"model":"test", "input":"hi", "store":false,
                "tools":[{"type":"function","name":"wait"}], "priority":top_priority,
                "session_id":"session-a", "cache_salt":"user-a",
                "nvext":{"cache_salt":native_salt, "extra_fields":["timing"], "backend_instance_id":123,
                    "agent_hints":{"priority":native_priority, "strict_priority":2, "osl":256,
                        "speculative_prefill":false, "future_hint":"preserved"}}});
            let ctx = rehydrate(serde_json::from_value(wire.clone()).unwrap(), &exec, None)
                .await
                .unwrap();
            for stream in [false, true] {
                let upstream: Value =
                    serde_json::from_str(&upstream_request(&exec, &ctx, stream, None, None).await.unwrap()).unwrap();
                let mut expected_nvext = wire["nvext"].clone();
                expected_nvext["agent_hints"]["priority"] = json!(expected);
                expected_nvext["cache_salt"] = json!(native_salt.filter(|salt| !salt.is_empty()).unwrap_or("user-a"));
                assert_eq!(upstream["nvext"], expected_nvext);
                for field in ["priority", "cache_salt", "session_id"] {
                    assert!(
                        upstream.get(field).is_none(),
                        "Dynamo uses its native wire format: {field}"
                    );
                }
                assert_eq!(ctx.enriched_request.priority, top_priority);
                assert_eq!(ctx.enriched_request.session_id.as_deref(), Some("session-a"));
                assert!(upstream.get("prompt_cache_options").is_none(), "TTL is never invented");
            }
        }
    }
}

#[tokio::test]
async fn tool_priority_is_opt_in_model_scoped_and_preserves_explicit_zero() {
    let capabilities = ModelCapabilities::new(BTreeMap::from([(
        "configured".to_owned(),
        ModelOverride {
            tool_request_priority: Some(80),
            ..Default::default()
        },
    )]));
    let exec = TestContext::new("http://127.0.0.1:1")
        .model_capabilities(capabilities)
        .build()
        .await;
    for model in ["configured", "other"] {
        for tools in [json!([]), json!([{"type":"function", "name":"wait"}])] {
            for priority in [None, Some(0), Some(-5), Some(100)] {
                let mut wire = json!({"model":model, "input":"hi", "store":false, "tools":tools});
                if let Some(priority) = priority {
                    wire["priority"] = json!(priority);
                }
                let ctx = rehydrate(serde_json::from_value(wire).unwrap(), &exec, None)
                    .await
                    .unwrap();
                for stream in [false, true] {
                    let upstream: Value =
                        serde_json::from_str(&upstream_request(&exec, &ctx, stream, None, None).await.unwrap())
                            .unwrap();
                    let expected = priority
                        .or_else(|| (model == "configured" && !tools.as_array().unwrap().is_empty()).then_some(80));
                    assert_eq!(upstream.get("priority"), expected.map(|value| json!(value)).as_ref());
                    assert!(upstream.get("session_id").is_none());
                    assert!(upstream.get("cache_salt").is_none());
                    assert!(upstream.get("prompt_cache_options").is_none());
                    assert_eq!(
                        ctx.enriched_request.priority, priority,
                        "defaults never alter canonical requests"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn automatic_priority_changes_with_tool_progress_without_overriding_callers() {
    let call = json!({"type":"function_call", "call_id":"probe", "name":"probe", "arguments":"{}"});
    let output = json!({"type":"function_call_output", "call_id":"probe", "output":"done"});
    let resumed = json!([call, output]);
    let later_user = json!([call, output, {"role":"user", "content":"next task"}]);
    let guidance = json!([call, output, {"role":"developer", "content":"agent ownership"}]);
    for backend in [ServingHintsBackend::Vllm, ServingHintsBackend::Dynamo] {
        let capabilities = ModelCapabilities::new(BTreeMap::from([(
            "test".into(),
            ModelOverride {
                serving_hints_backend: Some(backend),
                tool_request_priority: Some(80),
                tool_result_priority: Some(90),
                default_request_priority: Some(20),
                ..Default::default()
            },
        )]));
        let exec = TestContext::new("http://127.0.0.1:1")
            .model_capabilities(capabilities)
            .build()
            .await;
        for (input, tools, choice, expected) in [
            (json!("start"), true, "auto", 80),
            (resumed.clone(), true, "auto", 90),
            (guidance.clone(), true, "auto", 90),
            (later_user.clone(), true, "auto", 80),
            (resumed.clone(), true, "none", 20),
            (resumed.clone(), false, "auto", 20),
        ] {
            for explicit in [None, Some(i32::MIN), Some(0), Some(65)] {
                let wire = json!({"model":"test", "input":input, "store":false, "priority":explicit,
                    "tools":if tools { json!([{"type":"function", "name":"probe"}]) } else { json!([]) },
                    "tool_choice":choice});
                let ctx = rehydrate(serde_json::from_value(wire).unwrap(), &exec, None)
                    .await
                    .unwrap();
                for stream in [false, true] {
                    let sent: Value =
                        serde_json::from_str(&upstream_request(&exec, &ctx, stream, None, None).await.unwrap())
                            .unwrap();
                    let actual = if backend == ServingHintsBackend::Dynamo {
                        &sent["nvext"]["agent_hints"]["priority"]
                    } else {
                        &sent["priority"]
                    };
                    assert_eq!(actual, &json!(explicit.unwrap_or(expected)), "{backend:?}: {input}");
                    assert_eq!(ctx.enriched_request.priority, explicit);
                }
            }
        }
    }
}
