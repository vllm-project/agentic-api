use std::collections::{HashMap, HashSet};

use super::*;
use crate::events::{SseLine, normalize_sse_line};
use crate::executor::error::ResourceLimit;
use crate::executor::gateway_accumulator::GatewayStreamAccumulator;
use crate::executor::pipeline::test_support::ingest_lenient;
use crate::executor::request::RequestContext;
use crate::executor::upstream::tests::request_context;
use crate::tool::ToolType;
use crate::tool::handler::ToolError;
use crate::types::io::OutputItem;
use serde_json::{Value, json};

fn pipeline(validation: Validation, tools: &[(&str, ToolType)]) -> RoundIngestion {
    RoundIngestion::new(
        validation,
        TranslationContext::new(
            tools
                .iter()
                .map(|(name, kind)| ((*name).to_owned(), *kind))
                .collect::<HashMap<_, _>>(),
            HashSet::new(),
            tools.contains(&("tool_search", ToolType::ToolSearch)),
        ),
        None,
    )
}

/// The request whose identity `inject_ids` stamps on these rounds' payloads.
fn request_identity() -> RequestContext {
    let mut request = request_context();
    "resp_1".clone_into(&mut request.response_id);
    request.conversation_id = Some("conv_1".to_owned());
    request.original_request.previous_response_id = Some("resp_previous".to_owned());
    request
}

fn push(pipeline: &mut RoundIngestion, event: &Value) -> Translation {
    pipeline.push(SseLine::parse(&format!("data: {event}"))).unwrap()
}

fn start(pipeline: &mut RoundIngestion) {
    for event in ["response.created", "response.in_progress"] {
        push(
            pipeline,
            &json!({"type":event,"response":{"id":"resp_1","status":"in_progress"}}),
        );
    }
}

// Fixtures use the existing normalizer; the direct ingestion path receives frames, not SSE strings.
fn normalized_frame(event: &Value) -> EventFrame {
    normalize_sse_line(&format!("data: {event}")).expect("valid event fixture")
}

#[test]
fn the_final_payload_keeps_sampling_values_its_terminal_event_omits() {
    let mut round = pipeline(Validation::Strict, &[]);
    for event in [
        json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress","temperature":0.6,"top_p":0.9}}),
        json!({"type":"response.in_progress","response":{"id":"resp_1","status":"in_progress","temperature":0.7,"top_p":null}}),
        json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[]}}),
    ] {
        push(&mut round, &event);
    }
    let sampling = round.finish("test", None).unwrap().standard_fields.sampling;
    assert_eq!((sampling.temperature, sampling.top_p), (Some(0.7), Some(0.9)));
}

#[test]
fn normalized_frames_preserve_assembly_translation_and_gateway_ordering() {
    let events = [
        json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}),
        json!({"type":"response.in_progress","response":{"id":"resp_1","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"id":"rs_1","type":"reasoning","summary":[],"status":"in_progress"}}),
        json!({"type":"response.reasoning_summary_text.delta","output_index":0,
            "item_id":"rs_1","summary_index":0,"delta":"thinking"}),
        json!({"type":"response.output_item.done","output_index":0,
            "item":{"id":"rs_1","type":"reasoning","summary":[{"type":"summary_text","text":"thinking"}],"status":"completed"}}),
        json!({"type":"response.output_item.added","output_index":1,
            "item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"raw_echo","arguments":"","status":"in_progress"}}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,
            "item_id":"fc_1","delta":"{\"input\":\"hello\"}"}),
        json!({"type":"response.output_item.done","output_index":1,
            "item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"raw_echo","arguments":"{\"input\":\"hello\"}","status":"completed"}}),
        json!({"type":"response.completed","response":{"id":"resp_1","status":"completed",
            "usage":{"input_tokens":6,"output_tokens":3,"total_tokens":9,
                "input_tokens_details":{"cached_tokens":2},"output_tokens_details":{"reasoning_tokens":1}}}}),
    ];
    let mut results = Vec::new();
    for direct in [false, true] {
        let mut pipeline = pipeline(Validation::Strict, &[("raw_echo", ToolType::Custom)]);
        let mut gateway =
            GatewayStreamAccumulator::with_max_stream_event_bytes(crate::config::DEFAULT_MAX_STREAM_EVENT_BYTES);
        let mut delivered = Vec::new();
        for event in &events {
            let translation = if direct {
                pipeline.push_frame(normalized_frame(event)).unwrap()
            } else {
                push(&mut pipeline, event)
            };
            for mut frame in translation.frames {
                // The relay rebases upstream frames onto their round (`emit_upstream`).
                if let Some(index) = &mut frame.wire.output_index {
                    *index += 3;
                }
                if gateway.process_event(&mut frame) {
                    delivered.push(serde_json::to_value(frame.wire).unwrap());
                }
            }
        }
        let payload = pipeline.finish("model", None).unwrap();
        assert_eq!(payload.output.len(), 2);
        let usage = payload.usage.unwrap();
        assert_eq!(usage.total_tokens, 9);
        assert_eq!(usage.input_tokens_details.cached_tokens, 2);
        assert_eq!(usage.output_tokens_details.reasoning_tokens, 1);
        assert_eq!(delivered[3]["delta"], "thinking");
        let custom_done = delivered
            .iter()
            .find(|event| event["type"] == "response.output_item.done" && event["item"]["type"] == "custom_tool_call")
            .expect("function call is translated to its public custom-tool shape");
        assert_eq!(custom_done["item"]["input"], "hello");
        assert_eq!(custom_done["output_index"], 4);
        for (sequence, event) in delivered.iter().enumerate() {
            assert_eq!(event["sequence_number"], sequence);
        }
        results.push((delivered, serde_json::to_value(payload).unwrap()));
    }
    assert_eq!(results[0], results[1]);
}

#[test]
fn immediate_stop_ingests_typed_items_before_the_terminal_under_both_policies() {
    for validation in [Validation::Strict, Validation::Lenient] {
        let mut round = pipeline(validation, &[]);
        round.has_stop_conditions = true;
        start(&mut round);
        let terminal = json!({"type":"response.completed","response":{
            "id":"resp_1","status":"completed","output":[],"usage":{"output_tokens":1}
        }});
        let translation = push(&mut round, &terminal);
        let [added, done, completed] = translation.frames.as_slice() else {
            panic!("expected the stopped item lifecycle before the terminal")
        };
        let EventPayload::OutputItemAdded {
            item_id,
            output_index: Some(0),
            item_type: SSEItemType::Message,
            ..
        } = &added.payload
        else {
            panic!("expected a typed message opening at index zero")
        };
        assert!(matches!(
            &done.payload,
            EventPayload::OutputItemDone {
                item_id: id,
                output_index: Some(0),
                item_type: SSEItemType::Message,
                ..
            } if id == item_id
        ));
        let repeated = round.push_frame(normalized_frame(&terminal));
        match validation {
            Validation::Strict => assert!(repeated.unwrap_err().to_string().contains("after its terminal event")),
            Validation::Lenient => assert_eq!(repeated.unwrap().frames.len(), 1),
        }
        let public = serde_json::to_value(round.finish("model", None).unwrap().output).unwrap();
        assert_eq!(completed.wire.rest["response"]["output"], public);
        assert_eq!(public, json!([done.wire.rest["item"]]));
        assert_eq!(public[0]["id"], item_id.as_str());
        assert_eq!(public[0]["content"], json!([]));
    }
}

#[test]
fn an_immediate_stop_cannot_replace_an_upstream_item() {
    let terminal = json!({"type":"response.completed","response":{
        "id":"resp_1","status":"completed","output":[],"usage":{"output_tokens":1}
    }});
    for validation in [Validation::Strict, Validation::Lenient] {
        let mut round = pipeline(validation, &[]);
        round.has_stop_conditions = true;
        start(&mut round);
        push(
            &mut round,
            &json!({"type":"response.output_item.added","output_index":0,
            "item":{"id":"msg_upstream","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        );
        let result = round.push_frame(normalized_frame(&terminal));
        match validation {
            Validation::Strict => assert!(result.unwrap_err().to_string().contains("unfinished output items")),
            Validation::Lenient => {
                assert_eq!(result.unwrap().frames.len(), 1);
                let output = round.finish("model", None).unwrap().output;
                assert_eq!(output.len(), 1);
                assert_eq!(serde_json::to_value(output).unwrap()[0]["id"], "msg_upstream");
            }
        }
    }
    let mut strict = pipeline(Validation::Strict, &[]);
    strict.has_stop_conditions = true;
    start(&mut strict);
    let mut orphan = terminal;
    orphan["response"]["output"] = json!([{
        "id":"msg_orphan","type":"message","role":"assistant","status":"completed","content":[]
    }]);
    let error = strict.push_frame(normalized_frame(&orphan)).unwrap_err();
    assert!(error.to_string().contains("does not match completed item events"));
}

#[test]
fn normalized_frames_enforce_lifecycle_and_terminal_validation() {
    let delta = normalized_frame(&json!({"type":"response.output_text.delta","output_index":0,
        "item_id":"msg_1","content_index":0,"delta":"orphan"}));
    let mut out_of_order = pipeline(Validation::Strict, &[]);
    let error = out_of_order.push_frame(delta).unwrap_err();
    assert!(error.to_string().contains("lifecycle"));

    let mut missing_terminal = pipeline(Validation::Strict, &[]);
    for event in ["response.created", "response.in_progress"] {
        missing_terminal
            .push_frame(normalized_frame(&json!({
                "type":event,"response":{"id":"resp_1","status":"in_progress"}
            })))
            .unwrap();
    }
    let error = missing_terminal.finish("model", None).unwrap_err();
    assert!(error.to_string().contains("without a terminal event"));
}

#[test]
fn normalized_frames_enforce_retained_output_budget() {
    let mut pipeline = pipeline(Validation::Strict, &[]);
    pipeline.accumulator.budget = Some(ExecutorResponseBudget::with_limit(256));
    start(&mut pipeline);
    pipeline
        .push_frame(normalized_frame(
            &json!({"type":"response.output_item.added","output_index":0,
                "item":{"id":"msg_1","type":"message","role":"assistant","content":[],"status":"in_progress"}
            }),
        ))
        .unwrap();
    let error = pipeline
        .push_frame(normalized_frame(
            &json!({"type":"response.output_text.delta","output_index":0,
                "item_id":"msg_1","content_index":0,"delta":"x".repeat(257)
            }),
        ))
        .unwrap_err();
    assert!(matches!(
        error,
        ExecutorError::ResourceLimitExceeded {
            limit: ResourceLimit::ResponseBudget,
            ..
        }
    ));
}

#[test]
fn ignored_lines_keep_pending_and_gateway_deferral_boundaries() {
    let mut pipeline = pipeline(Validation::Lenient, &[("lookup", ToolType::Mcp)]);
    start(&mut pipeline);
    push(
        &mut pipeline,
        &json!({"type":"response.output_item.added","output_index":2,
        "item":{"id":"fc_2","type":"function_call","call_id":"call_2","arguments":"","status":"in_progress"}}),
    );
    for resolve in [false, true] {
        if resolve {
            let done = push(
                &mut pipeline,
                &json!({"type":"response.output_item.done","output_index":2,
                "item":{"id":"fc_2","type":"function_call","call_id":"call_2","name":"lookup","arguments":"{}","status":"completed"}}),
            );
            assert!(done.frames.is_empty());
        }
        for line in [
            ": heartbeat",
            "data: [DONE]",
            "data: {",
            "data:   ",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":9,\"item_id\":\"orphan\",\"delta\":\"ignored\"}",
        ] {
            let result = pipeline.push(SseLine::parse(line)).unwrap();
            assert!(result.frames.is_empty());
            assert_eq!(result.defer_from_output_index, Some(2));
        }
    }
    assert_eq!(pipeline.finish("model", None).unwrap().output.len(), 1);
}

#[test]
fn finish_applies_strict_and_lenient_eof_policy_and_folds_unfinished_items() {
    for validation in [Validation::Strict, Validation::Lenient] {
        let mut pipeline = pipeline(validation, &[]);
        start(&mut pipeline);
        push(
            &mut pipeline,
            &json!({"type":"response.output_item.added","output_index":0,
            "item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"echo","arguments":"","status":"in_progress"}}),
        );
        push(
            &mut pipeline,
            &json!({"type":"response.function_call_arguments.delta","output_index":0,
            "item_id":"fc_1","delta":"{\"value\":1}"}),
        );
        pipeline.push(ClassifiedSseLine::Done).unwrap();
        let result = pipeline.finish("model", Some("instructions"));
        match validation {
            Validation::Strict => assert!(result.unwrap_err().to_string().contains("without a terminal event")),
            Validation::Lenient => {
                let mut payload = result.unwrap();
                request_identity().inject_ids(&mut payload);
                assert_eq!(payload.status, "completed");
                assert_eq!(payload.model, "model");
                assert_eq!(payload.previous_response_id.as_deref(), Some("resp_previous"));
                assert_eq!(payload.instructions.as_deref(), Some("instructions"));
                let [OutputItem::FunctionCall(call)] = payload.output.as_slice() else {
                    panic!("folded function call");
                };
                assert_eq!(call.arguments, "{\"value\":1}");
            }
        }
    }
}

#[test]
fn finish_preserves_terminal_metadata_under_both_policies() {
    for validation in [Validation::Strict, Validation::Lenient] {
        for (event, status) in [
            ("response.completed", "completed"),
            ("response.failed", "failed"),
            ("response.incomplete", "incomplete"),
        ] {
            let mut pipeline = pipeline(validation, &[]);
            start(&mut pipeline);
            let error = json!({"code":"upstream_error","message":"diagnostic"});
            push(
                &mut pipeline,
                &json!({"type":event,"response":{
                    "id":"resp_1","status":status,"output":[],"error":error,
                    "incomplete_details":{"reason":"max_output_tokens"},
                    "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}
                }}),
            );
            let mut payload = pipeline.finish("model", None).unwrap();
            request_identity().inject_ids(&mut payload);
            assert_eq!(payload.status, if status == "failed" { "error" } else { status });
            assert_eq!(payload.id, "resp_1");
            assert_eq!(payload.conversation.as_deref(), Some("conv_1"));
            assert_eq!(payload.error, Some(error));
            assert_eq!(
                payload.incomplete_details.unwrap().reason.as_deref(),
                Some("max_output_tokens")
            );
            assert_eq!(payload.usage.unwrap().total_tokens, 5);
        }
    }
}

#[test]
fn native_code_interpreter_stream_passes_through_and_assembles() {
    let mut pipeline = pipeline(Validation::Strict, &[]);
    start(&mut pipeline);

    let added_item = json!({
        "type": "code_interpreter_call",
        "id": "ci_1",
        "container_id": "cntr_1",
        "code": "",
        "status": "in_progress",
        "outputs": null
    });
    let completed_item = json!({
        "type": "code_interpreter_call",
        "id": "ci_1",
        "container_id": "cntr_1",
        "code": "print(42)",
        "status": "completed",
        "outputs": [{"type": "logs", "logs": "42\n"}]
    });
    let events = [
        json!({"type": "response.output_item.added", "output_index": 0, "item": added_item}),
        json!({"type": "response.code_interpreter_call.in_progress", "output_index": 0, "item_id": "ci_1"}),
        json!({"type": "response.code_interpreter_call_code.delta", "output_index": 0, "item_id": "ci_1", "delta": "print("}),
        json!({"type": "response.code_interpreter_call_code.delta", "output_index": 0, "item_id": "ci_1", "delta": "42)"}),
        json!({"type": "response.code_interpreter_call_code.done", "output_index": 0, "item_id": "ci_1", "code": "print(42)"}),
        json!({"type": "response.code_interpreter_call.interpreting", "output_index": 0, "item_id": "ci_1"}),
        json!({"type": "response.code_interpreter_call.completed", "output_index": 0, "item_id": "ci_1"}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": completed_item.clone()}),
    ];

    for event in events {
        let event_type = event["type"].as_str().expect("event type");
        let translated = push(&mut pipeline, &event);
        assert_eq!(translated.frames.len(), 1, "{event_type} must pass through");
        assert_eq!(translated.frames[0].wire.event_type.as_deref(), Some(event_type));
    }

    push(
        &mut pipeline,
        &json!({
            "type": "response.completed",
            "response": {"id": "resp_1", "status": "completed", "output": [completed_item.clone()]}
        }),
    );
    let payload = pipeline.finish("model", None).expect("valid native stream");
    assert_eq!(
        serde_json::to_value(payload.output).expect("serialize output"),
        json!([completed_item])
    );
}

#[test]
fn unfinished_native_and_synthetic_search_require_an_aborted_response() {
    for native in [false, true] {
        for terminal in [None, Some("response.incomplete"), Some("response.failed")] {
            let mut pipeline = pipeline(Validation::Lenient, &[("tool_search", ToolType::ToolSearch)]);
            start(&mut pipeline);
            let item = if native {
                json!({"id":"tsc_1","type":"tool_search_call","call_id":"call_1","execution":"client","arguments":{},"status":"in_progress"})
            } else {
                json!({"id":"fc_1","type":"function_call","call_id":"call_1","name":"tool_search","arguments":"","status":"in_progress"})
            };
            let added = push(
                &mut pipeline,
                &json!({"type":"response.output_item.added","output_index":0,"item":item}),
            );
            if let Some(terminal) = terminal {
                let status = if terminal == "response.failed" {
                    "failed"
                } else {
                    "incomplete"
                };
                push(
                    &mut pipeline,
                    &json!({"type":terminal,"response":{"id":"resp_1","status":status,"output":[]}}),
                );
            }
            let result = pipeline.finish("model", None);
            match terminal {
                None => assert!(result.unwrap_err().to_string().contains("invalid tool-search call")),
                Some("response.failed") => assert!(result.unwrap().output.is_empty()),
                Some(_) => {
                    let payload = result.unwrap();
                    let [OutputItem::ToolSearchCall(call)] = payload.output.as_slice() else {
                        panic!("public incomplete search");
                    };
                    assert_eq!(call.id, added.frames[0].wire.rest["item"]["id"]);
                    assert_eq!(call.status, crate::types::tools::ToolSearchStatus::Incomplete);
                    assert_eq!(call.arguments, json!({}));
                }
            }
        }
    }
}

/// Synthetic single-turn stream: the text "GLOBE" split across three deltas.
// Same fixture as `tests/event_normalizer/cassette_flows.rs`, whose other tests still read it there.
const SIMULATED_SSE: &[&str] = &[
    r#"data: {"type":"response.created","response":{"id":"resp_abc","status":"in_progress","usage":null},"sequence_number":0}"#,
    r#"data: {"type":"response.in_progress","response":{"id":"resp_abc","status":"in_progress","usage":null},"sequence_number":1}"#,
    r#"data: {"type":"response.output_item.added","item":{"id":"msg_1","type":"message","status":"in_progress","content":[]},"output_index":0,"sequence_number":2}"#,
    r#"data: {"type":"response.content_part.added","content_index":0,"item_id":"msg_1","output_index":0,"part":{"type":"output_text","text":""},"sequence_number":3}"#,
    r#"data: {"type":"response.output_text.delta","content_index":0,"delta":"G","item_id":"msg_1","output_index":0,"sequence_number":4}"#,
    r#"data: {"type":"response.output_text.delta","content_index":0,"delta":"LO","item_id":"msg_1","output_index":0,"sequence_number":5}"#,
    r#"data: {"type":"response.output_text.delta","content_index":0,"delta":"BE","item_id":"msg_1","output_index":0,"sequence_number":6}"#,
    r#"data: {"type":"response.output_text.done","content_index":0,"item_id":"msg_1","output_index":0,"text":"GLOBE","sequence_number":7}"#,
    r#"data: {"type":"response.content_part.done","content_index":0,"item_id":"msg_1","output_index":0,"part":{"type":"output_text","text":"GLOBE"},"sequence_number":8}"#,
    r#"data: {"type":"response.output_item.done","item":{"id":"msg_1","type":"message","status":"completed","content":[{"type":"output_text","text":"GLOBE"}],"role":"assistant"},"output_index":0,"sequence_number":9}"#,
    r#"data: {"type":"response.completed","response":{"id":"resp_abc","status":"completed","usage":{"input_tokens":14,"output_tokens":4,"total_tokens":18}},"sequence_number":10}"#,
];

#[test]
fn sentinel_sequence_stream_preserves_terminal_usage_and_text() {
    // Synthetic protocol regression data, not a captured provider recording.
    let lines = SIMULATED_SSE.iter().map(|line| {
        let mut event: serde_json::Value = serde_json::from_str(line.strip_prefix("data: ").unwrap()).unwrap();
        event["sequence_number"] = (-1).into();
        format!("data: {event}")
    });
    let payload = ingest_lenient(lines, "test-model").expect("sentinel frames remain valid");
    assert_eq!(payload.status, "completed");
    assert_eq!(payload.output.len(), 1);
    assert!(matches!(&payload.output[0], OutputItem::Message(message) if message.id == "msg_1"));
    let serialized = serde_json::to_value(&payload).unwrap();
    assert_eq!(serialized["output"][0]["content"][0]["text"], "GLOBE");
    assert_eq!(serialized["usage"]["total_tokens"], 18);
}

/// A hosted search is the gateway's own call, so neither transport holds it to the client search's
/// rules; a client search is held to them on both.
#[test]
fn json_and_stream_classify_a_search_call_the_same_way() {
    let outputs = [
        ("unfinished call", vec![search_call("fc_1", "call_1", "in_progress")]),
        (
            "repeated call_id",
            vec![
                search_call("fc_1", "call_1", "completed"),
                search_call("fc_2", "call_1", "completed"),
            ],
        ),
    ];
    for (case, output) in outputs {
        let response = json!({"id": "resp_1", "object": "response", "status": "completed", "output": output});
        for hosted in [true, false] {
            let context = || search_context(hosted);

            let json_body =
                RoundIngestion::new(Validation::Lenient, context(), None).load_json_body(&response.to_string());
            let mut stream = RoundIngestion::new(Validation::Lenient, context(), None);
            let streamed = stream
                .push(SseLine::parse(&format!(
                    "data: {}",
                    json!({"type": "response.completed", "response": response})
                )))
                .map(|_| ());

            for (transport, result) in [("JSON body", json_body), ("stream", streamed)] {
                if hosted {
                    assert!(result.is_ok(), "{case}, {transport}, hosted search: {result:?}");
                } else {
                    assert!(
                        matches!(result, Err(ExecutorError::Tool(ToolError::InvalidUpstreamToolSearch))),
                        "{case}, {transport}, client search: {result:?}"
                    );
                }
            }
        }
    }
}

fn search_call(id: &str, call_id: &str, status: &str) -> Value {
    json!({
        "type": "function_call",
        "id": id,
        "call_id": call_id,
        "name": "tool_search",
        "arguments": "{}",
        "status": status
    })
}

/// A round where `tool_search` is the client's search, or a hosted search the gateway runs.
fn search_context(hosted: bool) -> TranslationContext {
    let context = TranslationContext::new(
        HashMap::from([("tool_search".to_owned(), ToolType::ToolSearch)]),
        HashSet::new(),
        true,
    );
    if hosted {
        context.with_gateway_owned_names(HashSet::from(["tool_search".to_owned()]))
    } else {
        context
    }
}

/// The public search items derive their ids from the upstream item id, so a repeated id would publish two
/// items with one id. Both transports reject it before the round's calls are planned, hosted or client.
#[test]
fn a_repeated_search_item_id_is_rejected_on_both_transports() {
    let output = [
        search_call("fc_1", "call_1", "completed"),
        search_call("fc_1", "call_2", "completed"),
    ];
    let response = json!({"id": "resp_1", "object": "response", "status": "completed", "output": output});
    let mut events = vec![json!({"type": "response.created", "response": {"id": "resp_1", "status": "in_progress"}})];
    for (index, item) in output.iter().enumerate() {
        let mut added = item.clone();
        added["status"] = json!("in_progress");
        added["arguments"] = json!("");
        events.push(json!({"type": "response.output_item.added", "output_index": index, "item": added}));
        events.push(
            json!({"type": "response.function_call_arguments.delta", "output_index": index,
            "item_id": item["id"], "delta": item["arguments"]}),
        );
        events.push(json!({"type": "response.output_item.done", "output_index": index, "item": item}));
    }
    events.push(json!({"type": "response.completed", "response": response}));

    for hosted in [true, false] {
        let json_body = RoundIngestion::new(Validation::Lenient, search_context(hosted), None)
            .load_json_body(&response.to_string());
        let mut stream = RoundIngestion::new(Validation::Lenient, search_context(hosted), None);
        let streamed = events
            .iter()
            .try_for_each(|event| stream.push(SseLine::parse(&format!("data: {event}"))).map(|_| ()));
        for (transport, result) in [("JSON body", json_body), ("stream", streamed)] {
            assert!(result.is_err(), "{transport}, hosted {hosted}: {result:?}");
        }
    }
}
