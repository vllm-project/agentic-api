use super::*;
use crate::events::{EventPayload, SSEEventType, SseLine};
use crate::executor::accumulator::{ResponseAccumulator, Validation};
use crate::executor::engine::upstream_events;
use crate::executor::modes::ResponseHandler;
use crate::executor::pipeline::RoundIngestion;
use crate::storage::ResponseStore;
use crate::tool::{
    ToolType, custom::public_item_id as custom_item_id, shell::public_item_id as shell_item_id,
    tool_search::public_item_id as search_item_id,
};
use crate::types::io::InOutItem;
use crate::types::request_response::RequestPayload;
use serde_json::Value;
use std::collections::HashMap;

fn test_context(tool_types: HashMap<String, ToolType>) -> TranslationContext {
    let active = tool_types.get("tool_search") == Some(&ToolType::ToolSearch);
    TranslationContext::new(tool_types, HashSet::new(), active)
}

fn sse(value: &Value) -> String {
    format!("data: {value}")
}

fn translate(
    accumulator: &mut ResponseAccumulator,
    translator: &mut TranslationDispatcher,
    value: &Value,
) -> Translation {
    RoundIngestion::translate_line(accumulator, SseLine::parse(&sse(value)), translator)
        .expect("translation succeeds")
        .expect("SSE event")
}

#[tokio::test]
async fn bare_provider_message_ids_remain_replayable_across_json_and_sse() {
    for raw in ["aa50fd35914b7610", "msg-123", "msg123"] {
        let public = format!("msg_{raw}");
        let payload = serde_json::json!({
            "id":"upstream", "object":"response", "model":"test", "status":"completed", "created_at":0,
            "output":[
                {"id":raw,"type":"message","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":"finished","annotations":[],"logprobs":[]}]},
                {"id":"msg_existing","type":"message","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":"existing","annotations":[],"logprobs":[]}]},
                {"id":"fc_existing","type":"function_call","call_id":raw,"name":"client_tool",
                    "arguments":"{}","status":"completed"}
            ]
        });
        let handler = ResponseHandler::new(ResponseStore::disabled());
        let mut invalid: Vec<InOutItem> = serde_json::from_value(payload["output"].clone()).unwrap();
        assert!(
            handler
                .resolve_input_items(&mut invalid, std::iter::empty())
                .await
                .is_err(),
            "client validation stays strict"
        );
        for stream in [false, true] {
            let context = TranslationContext::default().with_request_fields(&RequestPayload {
                store: false,
                ..RequestPayload::default()
            });
            let mut round = RoundIngestion::new(Validation::Strict, context, None);
            let mut frames = Vec::new();
            if stream {
                let mut events = Vec::<Value>::new();
                for line in upstream_events(&payload).lines() {
                    if let Some(data) = line.strip_prefix("data: ") {
                        events.push(serde_json::from_str(data).unwrap());
                    }
                }
                events.insert(
                    1,
                    serde_json::json!({"type":"response.in_progress",
                "response":{"id":"upstream","status":"in_progress","output":[]}}),
                );
                for (sequence, mut event) in events.into_iter().enumerate() {
                    event["sequence_number"] = serde_json::json!(sequence);
                    frames.extend(round.push(SseLine::parse(&sse(&event))).unwrap().frames);
                }
                for frame in frames {
                    let wire = serde_json::to_value(frame.wire).unwrap();
                    let index = wire["output_index"].as_u64();
                    if index == Some(0) {
                        if let Some(id) = wire.get("item_id") {
                            assert_eq!(id, &public);
                        }
                        if let Some(item) = wire.get("item") {
                            assert_eq!(item["id"], public);
                        }
                    }
                    if wire["type"] == "response.completed" {
                        assert_eq!(wire["response"]["output"][0]["id"], public);
                    }
                }
            } else {
                round.load_json_body(&payload.to_string()).unwrap();
            }
            let response = round.finish("test", None).unwrap();
            assert_eq!(response.output[0].id(), Some(public.as_str()));
            assert_eq!(response.output[1].id(), Some("msg_existing"));
            assert_eq!(response.output[2].id(), Some("fc_existing"));
            let OutputItem::FunctionCall(call) = &response.output[2] else {
                panic!("function call")
            };
            assert_eq!(call.call_id, raw);
            let mut history: Vec<InOutItem> =
                serde_json::from_value(serde_json::to_value(response.output).unwrap()).unwrap();
            handler
                .resolve_input_items(&mut history, std::iter::empty())
                .await
                .expect("returned history is accepted unchanged");
        }
    }
}

#[tokio::test]
async fn bare_provider_function_ids_are_public_without_changing_call_identity() {
    for (raw, kind, asynchronous, unnamed) in [
        ("843504fdc3165785", ToolType::Function, false, false),
        ("8d00640e121d1da0", ToolType::Function, true, false),
        ("9b19cfe961b24eba", ToolType::CodexNamespace, false, false),
        ("843504fdc3165785", ToolType::Function, false, true),
    ] {
        let public = format!("fc_{raw}");
        let call_id = format!("call_{raw}");
        let payload = serde_json::json!({
            "id":"upstream", "object":"response", "model":"test", "status":"completed", "created_at":0,
            "output":[
                {"id":raw,"type":"function_call","call_id":call_id,"name":"lookup",
                    "arguments":"{\"city\":\"Paris\"}","status":"completed"},
                {"id":"fc_existing","type":"function_call","call_id":"call_existing","name":"lookup",
                    "arguments":"{}","status":"completed"}
            ]
        });
        for stream in [false, true] {
            let context =
                test_context(HashMap::from([("lookup".into(), kind)])).with_async_tool_names(if asynchronous {
                    HashSet::from(["lookup".into()])
                } else {
                    HashSet::new()
                });
            let mut round = RoundIngestion::new(Validation::Strict, context, None);
            let mut deltas = 0;
            if stream {
                let mut events: Vec<Value> = upstream_events(&payload)
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .map(|data| serde_json::from_str(data).unwrap())
                    .collect();
                events.insert(
                    1,
                    serde_json::json!({"type":"response.in_progress",
                    "response":{"id":"upstream","status":"in_progress","output":[]}}),
                );
                for (sequence, mut event) in events.into_iter().enumerate() {
                    event["sequence_number"] = serde_json::json!(sequence);
                    if unnamed && event["type"] == "response.output_item.added" && event["output_index"] == 0 {
                        event["item"].as_object_mut().unwrap().remove("name");
                    }
                    for frame in round.push(SseLine::parse(&sse(&event))).unwrap().frames {
                        let wire = serde_json::to_value(frame.wire).unwrap();
                        if wire["output_index"] == 0 {
                            if let Some(id) = wire.get("item_id") {
                                assert_eq!(id, &public);
                            }
                            if let Some(item) = wire.get("item") {
                                assert_eq!(item["id"], public);
                                assert_eq!(item["call_id"], call_id);
                            }
                            if wire["type"] == "response.function_call_arguments.delta" {
                                deltas += 1;
                            }
                        }
                        if wire["type"] == "response.completed" {
                            assert_eq!(wire["response"]["output"][0]["id"], public);
                            assert_eq!(wire["response"]["output"][1]["id"], "fc_existing");
                        }
                    }
                }
                assert_eq!(deltas, 1);
            } else {
                round.load_json_body(&payload.to_string()).unwrap();
            }
            let response = round.finish("test", None).unwrap();
            assert_eq!(response.output[0].id(), Some(public.as_str()));
            assert_eq!(response.output[1].id(), Some("fc_existing"));
            let OutputItem::FunctionCall(call) = &response.output[0] else {
                panic!("function call")
            };
            assert_eq!(call.call_id, call_id);
            assert_eq!(call.arguments, "{\"city\":\"Paris\"}");
            assert_eq!(call.async_execution, asynchronous);
            let mut history: Vec<InOutItem> =
                serde_json::from_value(serde_json::to_value(response.output).unwrap()).unwrap();
            InOutItem::admit_all(&history, "input").unwrap();
            ResponseHandler::new(ResponseStore::disabled())
                .resolve_input_items(&mut history, std::iter::empty())
                .await
                .unwrap();
        }
    }
}

#[test]
fn public_function_id_normalization_keeps_other_tool_projection_ids() {
    let raw = "843504fdc3165785";
    for (name, kind, arguments, expected) in [
        (
            "raw_echo",
            ToolType::Custom,
            r#"{"input":"hello"}"#,
            custom_item_id(raw),
        ),
        ("shell", ToolType::Shell, r#"{"commands":["pwd"]}"#, shell_item_id(raw)),
        (
            "tool_search",
            ToolType::ToolSearch,
            r#"{"query":"weather"}"#,
            search_item_id(raw),
        ),
    ] {
        let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
        let context = test_context(HashMap::from([(name.into(), kind)]));
        let mut translator = TranslationDispatcher::new(context);
        for mut event in function_call_events(0, name, arguments) {
            if let Some(item) = event.get_mut("item") {
                item["id"] = serde_json::json!(raw);
            }
            if let Some(id) = event.get_mut("item_id") {
                *id = serde_json::json!(raw);
            }
            for frame in translate(&mut accumulator, &mut translator, &event).frames {
                if let Some(id) = frame.wire.rest.get("item_id") {
                    assert_eq!(id, &expected);
                }
                if let Some(item) = frame.wire.rest.get("item") {
                    assert_eq!(item["id"], expected);
                }
            }
        }
        translator.finish().unwrap();
    }
    for kind in [
        ToolType::Mcp,
        ToolType::WebSearch,
        ToolType::CodeInterpreter,
        ToolType::Custom,
        ToolType::Shell,
    ] {
        let context = test_context(HashMap::from([("private_tool".into(), kind)]));
        let mut output = vec![
            serde_json::from_value(serde_json::json!({"type":"function_call", "id":raw,
            "call_id":"call_original", "name":"private_tool", "arguments":"{}", "status":"completed"}))
            .unwrap(),
        ];
        context
            .normalize_response_output(&mut output, ResponseStatus::Completed, &HashSet::new())
            .unwrap();
        assert_eq!(output[0].id(), Some(raw), "private identity for {kind:?}");
    }
}

#[test]
fn custom_function_arguments_are_emitted_incrementally() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("raw_echo".to_owned(), ToolType::Custom)]));
    let mut translator = TranslationDispatcher::new(context);
    let mut frames = Vec::new();

    for event in [
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": "fc_custom",
                "type": "function_call",
                "status": "in_progress",
                "call_id": "call_custom",
                "name": "raw_echo",
                "arguments": ""
            }
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 0,
            "item_id": "fc_custom",
            "call_id": "call_custom",
            "delta": "{\"in"
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 0,
            "item_id": "fc_custom",
            "call_id": "call_custom",
            "delta": "put\":\"hello "
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 0,
            "item_id": "fc_custom",
            "call_id": "call_custom",
            "delta": "world\"}"
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.done",
            "output_index": 0,
            "item_id": "fc_custom",
            "call_id": "call_custom",
            "name": "raw_echo",
            "arguments": "{\"input\":\"hello world\"}"
        }),
        serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "fc_custom",
                "type": "function_call",
                "status": "completed",
                "call_id": "call_custom",
                "name": "raw_echo",
                "arguments": "{\"input\":\"hello world\"}"
            }
        }),
    ] {
        frames.extend(translate(&mut accumulator, &mut translator, &event).frames);
    }

    assert_eq!(
        frames.iter().map(|frame| frame.event_type).collect::<Vec<_>>(),
        [
            SSEEventType::OutputItemAdded,
            SSEEventType::CustomToolCallInputDelta,
            SSEEventType::CustomToolCallInputDelta,
            SSEEventType::CustomToolCallInputDone,
            SSEEventType::OutputItemDone,
        ]
    );
    assert_eq!(frames[0].wire.rest["item"]["type"], "custom_tool_call");
    assert_eq!(frames[1].wire.rest["delta"], "hello ");
    assert_eq!(frames[2].wire.rest["delta"], "world");
    assert_eq!(frames[3].wire.rest["input"], "hello world");
    assert_eq!(frames[4].wire.rest["item"]["input"], "hello world");
}

#[test]
fn custom_input_deltas_match_authoritative_done_input() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("raw_echo".to_owned(), ToolType::Custom)]));
    let mut translator = TranslationDispatcher::new(context);
    let events = [
        serde_json::json!({
            "type": "response.output_item.added", "output_index": 0,
            "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1",
                "name": "raw_echo", "arguments": "", "status": "in_progress"}
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta", "output_index": 0,
            "item_id": "fc_1", "call_id": "call_1", "delta": "{\"input\":\"hello\""
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.done", "output_index": 0,
            "item_id": "fc_1", "call_id": "call_1", "name": "raw_echo",
            "arguments": "{\"input\":\"hello\",\"extra\":true}"
        }),
        serde_json::json!({
            "type": "response.output_item.done", "output_index": 0,
            "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1",
                "name": "raw_echo", "arguments": "{\"input\":\"hello\",\"extra\":true}", "status": "completed"}
        }),
    ];

    let mut frames = Vec::new();
    for event in events {
        frames.extend(translate(&mut accumulator, &mut translator, &event).frames);
    }
    let deltas = frames
        .iter()
        .filter(|frame| frame.event_type == SSEEventType::CustomToolCallInputDelta)
        .filter_map(|frame| frame.wire.rest["delta"].as_str())
        .collect::<String>();
    let done = frames
        .iter()
        .find(|frame| frame.event_type == SSEEventType::CustomToolCallInputDone)
        .and_then(|frame| frame.wire.rest["input"].as_str())
        .expect("input.done");

    assert_eq!(deltas, done);
}

#[test]
fn custom_input_rejects_authoritative_value_that_contradicts_deltas() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("raw_echo".to_owned(), ToolType::Custom)]));
    let mut translator = TranslationDispatcher::new(context);
    let events = [
        serde_json::json!({
            "type": "response.output_item.added", "output_index": 0,
            "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1",
                "name": "raw_echo", "arguments": "", "status": "in_progress"}
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta", "output_index": 0,
            "item_id": "fc_1", "call_id": "call_1", "delta": "{\"input\":\"hello\"}"
        }),
    ];
    for event in events {
        translate(&mut accumulator, &mut translator, &event);
    }
    let done = serde_json::json!({
        "type": "response.function_call_arguments.done", "output_index": 0,
        "item_id": "fc_1", "call_id": "call_1", "name": "raw_echo",
        "arguments": "{\"input\":\"bye\"}"
    });

    let error = RoundIngestion::translate_line(&mut accumulator, SseLine::parse(&sse(&done)), &mut translator)
        .expect_err("contradictory final input must fail");
    assert!(error.to_string().contains("contradicts streamed custom tool input"));
}

#[test]
fn malformed_custom_input_escape_is_rejected() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("raw_echo".to_owned(), ToolType::Custom)]));
    let mut translator = TranslationDispatcher::new(context);
    let added = serde_json::json!({
        "type": "response.output_item.added", "output_index": 0,
        "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1",
            "name": "raw_echo", "arguments": "", "status": "in_progress"}
    });
    translate(&mut accumulator, &mut translator, &added);
    let delta = serde_json::json!({
        "type": "response.function_call_arguments.delta", "output_index": 0,
        "item_id": "fc_1", "call_id": "call_1", "delta": r#"{"input":"\q"#
    });

    let error = RoundIngestion::translate_line(&mut accumulator, SseLine::parse(&sse(&delta)), &mut translator)
        .expect_err("invalid JSON string escape must fail");
    assert!(error.to_string().contains("invalid custom tool input"));
}

#[test]
fn custom_input_waits_for_split_unicode_surrogate_pair() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("raw_echo".to_owned(), ToolType::Custom)]));
    let mut translator = TranslationDispatcher::new(context);
    let events = [
        serde_json::json!({
            "type": "response.output_item.added", "output_index": 0,
            "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1",
                "name": "raw_echo", "arguments": "", "status": "in_progress"}
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta", "output_index": 0,
            "item_id": "fc_1", "call_id": "call_1", "delta": r#"{"input":"hi \uD83D"#
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta", "output_index": 0,
            "item_id": "fc_1", "call_id": "call_1", "delta": r#"\uDE00"}"#
        }),
    ];

    let frames = events
        .iter()
        .flat_map(|event| translate(&mut accumulator, &mut translator, event).frames)
        .collect::<Vec<_>>();
    let input = frames
        .iter()
        .filter(|frame| frame.event_type == SSEEventType::CustomToolCallInputDelta)
        .filter_map(|frame| frame.wire.rest["delta"].as_str())
        .collect::<String>();

    assert_eq!(input, "hi 😀");
}

#[test]
fn custom_input_over_limit_is_rejected() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("raw_echo".to_owned(), ToolType::Custom)]));
    let mut translator = TranslationDispatcher::new(context);
    let added = serde_json::json!({
        "type": "response.output_item.added", "output_index": 0,
        "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1",
            "name": "raw_echo", "arguments": "", "status": "in_progress"}
    });
    translate(&mut accumulator, &mut translator, &added);
    let oversized = serde_json::json!({
        "type": "response.function_call_arguments.delta", "output_index": 0,
        "item_id": "fc_1", "call_id": "call_1",
        "delta": format!("{{\"input\":\"{}", "x".repeat(MAX_PENDING_FUNCTION_BYTES + 1))
    });

    let error = RoundIngestion::translate_line(&mut accumulator, SseLine::parse(&sse(&oversized)), &mut translator)
        .expect_err("oversized custom input must fail");
    assert!(error.to_string().contains("function-call SSE exceeded"));
}

fn function_call_events(output_index: u32, name: &str, arguments: &str) -> Vec<Value> {
    let item_id = format!("fc_{output_index}");
    let call_id = format!("call_{output_index}");
    vec![
        serde_json::json!({
            "type": "response.output_item.added", "output_index": output_index,
            "item": {"id": item_id, "type": "function_call", "status": "in_progress",
                     "call_id": call_id, "name": name, "arguments": ""}
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta", "output_index": output_index,
            "item_id": item_id, "call_id": call_id, "delta": arguments
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.done", "output_index": output_index,
            "item_id": item_id, "call_id": call_id, "name": name, "arguments": arguments
        }),
        serde_json::json!({
            "type": "response.output_item.done", "output_index": output_index,
            "item": {"id": item_id, "type": "function_call", "status": "completed",
                     "call_id": call_id, "name": name, "arguments": arguments}
        }),
    ]
}

/// Async client calls carry `async: true` on their public item lifecycle (stream) and on the
/// round's final call items; other client calls are unchanged. Custom calls keep the marker in
/// their restored public shape. A streamed item, its event payload and the final output item agree.
#[test]
fn async_tool_calls_are_marked_on_stream_items_and_final_output() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([
        ("get_weather".to_owned(), ToolType::Function),
        ("get_time".to_owned(), ToolType::Function),
        ("echo".to_owned(), ToolType::Custom),
    ]))
    .with_async_tool_names(HashSet::from(["get_weather".to_owned(), "echo".to_owned()]));
    let mut translator = TranslationDispatcher::new(context);

    let mut lifecycle = Vec::new();
    let mut done_items = Vec::new();
    for (index, name, arguments) in [
        (0, "get_weather", r#"{"city":"Paris"}"#),
        (1, "get_time", r#"{"city":"Tokyo"}"#),
        (2, "echo", r#"{"input":"hi"}"#),
    ] {
        for event in function_call_events(index, name, arguments) {
            for frame in translate(&mut accumulator, &mut translator, &event).frames {
                if matches!(
                    frame.event_type,
                    SSEEventType::OutputItemAdded | SSEEventType::OutputItemDone
                ) {
                    lifecycle.push((index, frame.wire.rest["item"].clone()));
                }
                if frame.event_type == SSEEventType::OutputItemDone {
                    // Built frames carry no payload; a passed-through one must agree with the wire.
                    if let EventPayload::OutputItemDone { item, .. } = &frame.payload {
                        assert_eq!(item, &frame.wire.rest["item"], "payload and wire items agree");
                    }
                    done_items.push(frame.wire.rest["item"].clone());
                }
            }
        }
    }
    assert_eq!(lifecycle.len(), 6, "added and done for each call");
    for (index, item) in &lifecycle {
        let expected = *index != 1;
        assert_eq!(
            item.get("async") == Some(&Value::Bool(true)),
            expected,
            "{index}: {item}"
        );
    }
    assert!(
        lifecycle
            .iter()
            .any(|(index, item)| *index == 2 && item["type"] == "custom_tool_call"),
        "custom calls are restored to their public shape"
    );

    // The final output holds the upstream items, which carry no marker.
    let mut output: Vec<OutputItem> = done_items[..2]
        .iter()
        .map(|item| {
            let mut upstream = item.clone();
            upstream.as_object_mut().unwrap().remove("async");
            serde_json::from_value(upstream).unwrap()
        })
        .collect();
    translator
        .finish()
        .unwrap()
        .normalize_response_output(&mut output, ResponseStatus::Completed)
        .unwrap();
    let marked: Vec<bool> = output
        .iter()
        .map(|item| matches!(item, OutputItem::FunctionCall(call) if call.async_execution))
        .collect();
    assert_eq!(marked, [true, false]);
    let finals: Vec<Value> = output.iter().map(|item| serde_json::to_value(item).unwrap()).collect();
    assert_eq!(finals, done_items[..2], "streamed and final call items agree");
}

/// Marking an async call keeps what the upstream item left out: a call identified only by its
/// `item_id` keeps that ID, and an added call without a status stays in progress.
#[test]
fn async_marking_keeps_the_upstream_id_and_in_progress_status() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("get_weather".to_owned(), ToolType::Function)]))
        .with_async_tool_names(HashSet::from(["get_weather".to_owned()]));
    let mut translator = TranslationDispatcher::new(context);
    let mut events = function_call_events(0, "get_weather", r#"{"city":"Paris"}"#);
    for event in &mut events {
        let added = event["type"] == "response.output_item.added";
        if let Some(item) = event.get_mut("item").and_then(Value::as_object_mut) {
            let id = item.insert("id".to_owned(), Value::from("")).unwrap();
            item.insert("item_id".to_owned(), id);
            if added {
                item.insert("status".to_owned(), Value::Null);
            }
        }
    }
    let mut items = Vec::new();
    for event in &events {
        for frame in translate(&mut accumulator, &mut translator, event).frames {
            if matches!(
                frame.event_type,
                SSEEventType::OutputItemAdded | SSEEventType::OutputItemDone
            ) {
                items.push(frame.wire.rest["item"].clone());
            }
        }
    }
    assert_eq!(items.len(), 2, "{items:?}");
    assert!(
        items.iter().all(|item| item["id"] == "fc_0" && item["async"] == true),
        "{items:?}"
    );
    assert_eq!(items[0]["status"], "in_progress");
    assert_eq!(items[1]["status"], "completed");
}

#[test]
fn ordinary_functions_pass_through_unchanged() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("echo".to_owned(), ToolType::Function)]));
    let mut translator = TranslationDispatcher::new(context);
    let event = serde_json::json!({
        "type": "response.output_item.added",
        "output_index": 3,
        "item": {
            "id": "fc_echo",
            "type": "function_call",
            "call_id": "call_echo",
            "name": "echo",
            "arguments": ""
        }
    });

    let translated = translate(&mut accumulator, &mut translator, &event);

    assert_eq!(translated.frames.len(), 1);
    assert_eq!(translated.frames[0].event_type, SSEEventType::OutputItemAdded);
    assert_eq!(translated.frames[0].wire.rest["item"]["type"], "function_call");
    assert_eq!(translated.defer_from_output_index, None);
}

#[test]
fn unnamed_function_frames_are_recovered_by_output_index_when_done_binds_id() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("echo".to_owned(), ToolType::Function)]));
    let mut translator = TranslationDispatcher::new(context);
    let mut frames = Vec::new();
    let mut defer_boundaries = Vec::new();

    for event in [
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 1,
            "item": {
                "id": "",
                "type": "function_call",
                "status": "in_progress",
                "call_id": "call_echo",
                "arguments": ""
            }
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 1,
            "item_id": "",
            "call_id": "call_echo",
            "delta": "{\"value\":1}"
        }),
        serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 1,
            "item": {
                "id": "fc_stable",
                "type": "function_call",
                "status": "completed",
                "call_id": "call_echo",
                "name": "echo",
                "arguments": "{\"value\":1}"
            }
        }),
    ] {
        let translated = translate(&mut accumulator, &mut translator, &event);
        defer_boundaries.push(translated.defer_from_output_index);
        frames.extend(translated.frames);
    }

    assert_eq!(
        frames.iter().map(|frame| frame.event_type).collect::<Vec<_>>(),
        [
            SSEEventType::OutputItemAdded,
            SSEEventType::FunctionCallArgumentsDelta,
            SSEEventType::OutputItemDone,
        ]
    );
    assert_eq!(frames[0].wire.rest["item"]["id"], "");
    assert_eq!(frames[1].wire.rest["item_id"], "");
    assert_eq!(frames[2].wire.rest["item"]["id"], "fc_stable");
    assert_eq!(defer_boundaries, [Some(1), Some(1), None]);
}

#[test]
fn unnamed_custom_function_is_recovered_by_output_index_when_done_binds_id() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("raw_echo".to_owned(), ToolType::Custom)]));
    let mut translator = TranslationDispatcher::new(context);
    let events = [
        serde_json::json!({
            "type": "response.output_item.added", "output_index": 1,
            "item": {"id": "", "type": "function_call", "status": "in_progress",
                "call_id": "call_echo", "arguments": ""}
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta", "output_index": 1,
            "item_id": "", "call_id": "call_echo", "delta": "{\"input\":\"hello\"}"
        }),
        serde_json::json!({
            "type": "response.output_item.done", "output_index": 1,
            "item": {"id": "fc_stable", "type": "function_call", "status": "completed",
                "call_id": "call_echo", "name": "raw_echo", "arguments": "{\"input\":\"hello\"}"}
        }),
    ];

    let frames = events
        .iter()
        .flat_map(|event| translate(&mut accumulator, &mut translator, event).frames)
        .collect::<Vec<_>>();

    assert_eq!(
        frames.iter().map(|frame| frame.event_type).collect::<Vec<_>>(),
        [
            SSEEventType::OutputItemAdded,
            SSEEventType::CustomToolCallInputDelta,
            SSEEventType::CustomToolCallInputDone,
            SSEEventType::OutputItemDone,
        ]
    );
    assert_eq!(frames[0].wire.rest["item"]["id"], "ctc_stable");
    assert_eq!(frames[1].wire.rest["item_id"], "ctc_stable");
    assert_eq!(frames[2].wire.rest["item_id"], "ctc_stable");
    assert_eq!(frames[3].wire.rest["item"]["id"], "ctc_stable");
}

#[test]
fn parallel_unnamed_functions_with_empty_ids_remain_distinct() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([
        ("first".to_owned(), ToolType::Function),
        ("second".to_owned(), ToolType::Function),
    ]));
    let mut translator = TranslationDispatcher::new(context);
    let events = [
        serde_json::json!({
            "type": "response.output_item.added", "output_index": 0,
            "item": {"id": "", "type": "function_call", "arguments": ""}
        }),
        serde_json::json!({
            "type": "response.output_item.added", "output_index": 1,
            "item": {"id": "", "type": "function_call", "arguments": ""}
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta", "output_index": 0,
            "item_id": "", "delta": "{\"value\":\"a\"}"
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta", "output_index": 1,
            "item_id": "", "delta": "{\"value\":\"b\"}"
        }),
        serde_json::json!({
            "type": "response.output_item.done", "output_index": 0,
            "item": {"id": "fc_first", "type": "function_call", "call_id": "call_first",
                "name": "first", "arguments": "{\"value\":\"a\"}", "status": "completed"}
        }),
        serde_json::json!({
            "type": "response.output_item.done", "output_index": 1,
            "item": {"id": "fc_second", "type": "function_call", "call_id": "call_second",
                "name": "second", "arguments": "{\"value\":\"b\"}", "status": "completed"}
        }),
    ];

    let mut frames = Vec::new();
    for event in events {
        frames.extend(translate(&mut accumulator, &mut translator, &event).frames);
    }

    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame.event_type == SSEEventType::OutputItemAdded)
            .count(),
        2
    );
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame.event_type == SSEEventType::OutputItemDone)
            .count(),
        2
    );
}

#[test]
fn parallel_named_custom_functions_with_empty_ids_remain_distinct() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([
        ("first".to_owned(), ToolType::Custom),
        ("second".to_owned(), ToolType::Custom),
    ]));
    let mut translator = TranslationDispatcher::new(context);
    let events = [
        serde_json::json!({
            "type": "response.output_item.added", "output_index": 0,
            "item": {"id": "", "type": "function_call", "call_id": "call_first",
                "name": "first", "arguments": "", "status": "in_progress"}
        }),
        serde_json::json!({
            "type": "response.output_item.added", "output_index": 1,
            "item": {"id": "", "type": "function_call", "call_id": "call_second",
                "name": "second", "arguments": "", "status": "in_progress"}
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta", "output_index": 0,
            "item_id": "", "call_id": "call_first", "delta": "{\"input\":\"a\"}"
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta", "output_index": 1,
            "item_id": "", "call_id": "call_second", "delta": "{\"input\":\"b\"}"
        }),
    ];

    let frames = events
        .iter()
        .flat_map(|event| translate(&mut accumulator, &mut translator, event).frames)
        .collect::<Vec<_>>();
    let deltas = frames
        .iter()
        .filter(|frame| frame.event_type == SSEEventType::CustomToolCallInputDelta)
        .map(|frame| (frame.wire.output_index, frame.wire.rest["delta"].as_str()))
        .collect::<Vec<_>>();

    assert_eq!(deltas, [(Some(0), Some("a")), (Some(1), Some("b"))]);
}

#[test]
fn unnamed_custom_function_with_empty_id_uses_one_public_id() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("raw_echo".to_owned(), ToolType::Custom)]));
    let mut translator = TranslationDispatcher::new(context);
    let events = [
        serde_json::json!({
            "type": "response.output_item.added", "output_index": 0,
            "item": {"id": "", "type": "function_call", "call_id": "call_1", "arguments": ""}
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta", "output_index": 0,
            "item_id": "", "call_id": "call_1", "delta": "{\"input\":\"hello\"}"
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.done", "output_index": 0,
            "item_id": "", "call_id": "call_1", "name": "raw_echo",
            "arguments": "{\"input\":\"hello\"}"
        }),
    ];

    let frames = events
        .iter()
        .flat_map(|event| translate(&mut accumulator, &mut translator, event).frames)
        .collect::<Vec<_>>();
    let added_id = frames
        .iter()
        .find(|frame| frame.event_type == SSEEventType::OutputItemAdded)
        .and_then(|frame| frame.wire.rest["item"]["id"].as_str())
        .expect("custom item id");
    let lifecycle_ids = frames.iter().filter_map(|frame| {
        matches!(
            frame.event_type,
            SSEEventType::CustomToolCallInputDelta | SSEEventType::CustomToolCallInputDone
        )
        .then(|| frame.wire.rest["item_id"].as_str())
        .flatten()
    });

    assert!(lifecycle_ids.eq(std::iter::repeat_n(added_id, 2)));
}

#[test]
fn gateway_owned_functions_are_suppressed_and_mark_the_defer_boundary() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("web_search".to_owned(), ToolType::WebSearch)]));
    let mut translator = TranslationDispatcher::new(context);
    let added = serde_json::json!({
        "type": "response.output_item.added",
        "output_index": 2,
        "item": {
            "id": "fc_search",
            "type": "function_call",
            "call_id": "call_search",
            "name": "web_search",
            "arguments": ""
        }
    });
    let delta = serde_json::json!({
        "type": "response.function_call_arguments.delta",
        "output_index": 2,
        "item_id": "fc_search",
        "call_id": "call_search",
        "delta": "{}"
    });

    let added = translate(&mut accumulator, &mut translator, &added);
    let delta = translate(&mut accumulator, &mut translator, &delta);

    assert!(added.frames.is_empty());
    assert_eq!(added.defer_from_output_index, Some(2));
    assert!(delta.frames.is_empty());
    assert_eq!(delta.defer_from_output_index, Some(2));
}

/// An async call that precedes the round's first gateway call streams at once, as in the recorded
/// `OpenAI` web-search response. One that follows it keeps output-index order: it is released with
/// the gateway call's lifecycle, after that tool completes.
#[test]
fn async_calls_keep_output_order_around_gateway_calls() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([
        ("get_weather".to_owned(), ToolType::Function),
        ("web_search".to_owned(), ToolType::WebSearch),
    ]))
    .with_gateway_owned_names(HashSet::from(["web_search".to_owned()]))
    .with_async_tool_names(HashSet::from(["get_weather".to_owned()]));
    let mut translator = TranslationDispatcher::new(context);

    let mut async_frames = Vec::new();
    for event in function_call_events(0, "get_weather", r#"{"city":"Paris"}"#) {
        let translated = translate(&mut accumulator, &mut translator, &event);
        assert_eq!(
            translated.defer_from_output_index, None,
            "nothing precedes the async call"
        );
        async_frames.extend(translated.frames);
    }
    assert!(!async_frames.is_empty(), "the async call streams immediately");
    for event in function_call_events(1, "web_search", r#"{"query":"Lisbon"}"#) {
        let translated = translate(&mut accumulator, &mut translator, &event);
        assert!(
            translated.frames.is_empty(),
            "the gateway produces the search lifecycle"
        );
        assert_eq!(translated.defer_from_output_index, Some(1));
    }
    for event in function_call_events(2, "get_weather", r#"{"city":"Rome"}"#) {
        let translated = translate(&mut accumulator, &mut translator, &event);
        assert_eq!(
            translated.defer_from_output_index,
            Some(1),
            "a later async call is held behind the gateway call"
        );
        for frame in translated.frames {
            assert!(frame.wire.output_index.is_some_and(|index| index > 1));
        }
    }
}

#[test]
fn synthetic_tool_search_emits_public_frames_but_accumulates_function_call() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("tool_search".to_owned(), ToolType::ToolSearch)]));
    let mut translator = TranslationDispatcher::new(context);
    let events = [
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": "fc_search",
                "type": "function_call",
                "call_id": "call_search",
                "name": "tool_search",
                "arguments": "",
                "status": "in_progress"
            }
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 0,
            "item_id": "fc_search",
            "call_id": "call_search",
            "delta": "[\"weather\",\"timezone\"]"
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.done",
            "output_index": 0,
            "item_id": "fc_search",
            "call_id": "call_search",
            "name": "tool_search",
            "arguments": "[\"weather\",\"timezone\"]"
        }),
        serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "fc_search",
                "type": "function_call",
                "call_id": "call_search",
                "name": "tool_search",
                "arguments": "[\"weather\",\"timezone\"]",
                "status": "completed"
            }
        }),
        serde_json::json!({
            "type": "response.completed",
            "response": {"id": "resp_1", "status": "completed", "output": []}
        }),
    ];

    let frames = events
        .iter()
        .flat_map(|event| translate(&mut accumulator, &mut translator, event).frames)
        .collect::<Vec<_>>();
    let outcome = translator.finish().expect("completed lifecycle");
    assert!(outcome.unfinished_tool_search_item_ids.is_empty());
    assert_eq!(
        frames
            .iter()
            .filter(|frame| {
                matches!(
                    frame.event_type,
                    SSEEventType::OutputItemAdded | SSEEventType::OutputItemDone
                ) && frame.wire.rest["item"]["type"] == "tool_search_call"
            })
            .count(),
        2
    );
    assert!(
        frames
            .iter()
            .all(|frame| !matches!(frame.event_type, SSEEventType::FunctionCallArgumentsDelta))
    );
    let completed = frames
        .iter()
        .find(|frame| frame.event_type == SSEEventType::OutputItemDone)
        .expect("synthetic search emits a completed public item");
    assert_eq!(
        completed.wire.rest["item"]["arguments"],
        serde_json::json!(["weather", "timezone"])
    );

    let payload = accumulator.finalize("test", None);
    assert!(matches!(payload.output.as_slice(), [OutputItem::FunctionCall(_)]));
}

#[test]
fn duplicate_tool_search_call_id_is_rejected_across_native_and_synthetic_shapes() {
    let synthetic = |output_index: u32, suffix: &str| {
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": output_index,
            "item": {
                "id": format!("fc_{suffix}"),
                "type": "function_call",
                "call_id": format!("call_{suffix}"),
                "name": "tool_search",
                "arguments": "",
                "status": "in_progress"
            }
        })
    };
    let native = |output_index: u32, suffix: &str| {
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": output_index,
            "item": {
                "id": format!("tsc_{suffix}"),
                "type": "tool_search_call",
                "call_id": format!("call_{suffix}"),
                "execution": "client",
                "arguments": {},
                "status": "in_progress"
            }
        })
    };
    let cases = [
        (
            "synthetic then synthetic",
            synthetic(0, "first"),
            synthetic(1, "second"),
        ),
        ("native then native", native(0, "first"), native(1, "second")),
        ("synthetic then native", synthetic(0, "first"), native(1, "second")),
        ("native then synthetic", native(0, "first"), synthetic(1, "second")),
    ];

    for (case, first, mut second) in cases {
        second["item"]["call_id"] = first["item"]["call_id"].clone();
        let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
        let context = test_context(HashMap::from([("tool_search".to_owned(), ToolType::ToolSearch)]));
        let mut translator = TranslationDispatcher::new(context);
        let first = RoundIngestion::translate_line(&mut accumulator, SseLine::parse(&sse(&first)), &mut translator)
            .expect(case)
            .expect("first search event");
        assert_eq!(first.frames.len(), 1, "{case}: first added frame remains public");

        let error = RoundIngestion::translate_line(&mut accumulator, SseLine::parse(&sse(&second)), &mut translator)
            .expect_err(case);
        assert!(
            matches!(
                error,
                ExecutorError::Tool(crate::tool::ToolError::InvalidUpstreamToolSearch)
            ),
            "{case}"
        );
    }
}

#[test]
fn terminal_output_rejects_duplicate_tool_search_call_ids() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("tool_search".to_owned(), ToolType::ToolSearch)]));
    let mut translator = TranslationDispatcher::new(context);
    let terminal = serde_json::json!({
        "type": "response.incomplete",
        "response": {
            "id": "resp_1",
            "status": "incomplete",
            "output": [
                {
                    "id": "tsc_native",
                    "type": "tool_search_call",
                    "call_id": "call_native",
                    "execution": "client",
                    "arguments": {},
                    "status": "incomplete"
                },
                {
                    "id": "fc_synthetic",
                    "type": "function_call",
                    "call_id": "call_native",
                    "name": "tool_search",
                    "arguments": "",
                    "status": "in_progress"
                }
            ]
        }
    });

    let error = RoundIngestion::translate_line(&mut accumulator, SseLine::parse(&sse(&terminal)), &mut translator)
        .expect_err("terminal response must not contain duplicate search call IDs");
    assert!(matches!(
        error,
        ExecutorError::Tool(crate::tool::ToolError::InvalidUpstreamToolSearch)
    ));
}

#[test]
fn native_done_cannot_reuse_synthetic_identity_after_terminal_event() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("tool_search".to_owned(), ToolType::ToolSearch)]));
    let mut translator = TranslationDispatcher::new(context);
    for event in [
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": "fc_search", "type": "function_call", "call_id": "call_search",
                "name": "tool_search", "arguments": "", "status": "in_progress"
            }
        }),
        serde_json::json!({
            "type": "response.incomplete",
            "response": {
                "id": "resp_1", "status": "incomplete",
                "output": [{
                    "id": "fc_search", "type": "function_call", "call_id": "call_search",
                    "name": "tool_search", "arguments": "", "status": "in_progress"
                }]
            }
        }),
    ] {
        translate(&mut accumulator, &mut translator, &event);
    }
    let native_done = serde_json::json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": {
            "id": "tsc_search", "type": "tool_search_call", "call_id": "call_search",
            "execution": "client", "arguments": {}, "status": "completed"
        }
    });

    let error = RoundIngestion::translate_line(&mut accumulator, SseLine::parse(&sse(&native_done)), &mut translator)
        .expect_err("native done must not reuse a synthetic call identity");
    assert!(matches!(
        error,
        ExecutorError::Tool(crate::tool::ToolError::InvalidUpstreamToolSearch)
    ));
}

#[test]
fn synthetic_tool_search_rejects_non_string_name_in_buffered_added_item() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("tool_search".to_owned(), ToolType::ToolSearch)]));
    let mut translator = TranslationDispatcher::new(context);
    translate(
        &mut accumulator,
        &mut translator,
        &serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": "fc_search", "type": "function_call", "call_id": "call_search",
                "name": 7, "arguments": "", "status": "in_progress"
            }
        }),
    );
    let arguments_done = serde_json::json!({
        "type": "response.function_call_arguments.done",
        "output_index": 0,
        "item_id": "fc_search",
        "call_id": "call_search",
        "name": "tool_search",
        "arguments": "{}"
    });

    let error =
        RoundIngestion::translate_line(&mut accumulator, SseLine::parse(&sse(&arguments_done)), &mut translator)
            .expect_err("a malformed buffered name must not be overwritten");
    assert!(matches!(
        error,
        ExecutorError::Tool(crate::tool::ToolError::InvalidUpstreamToolSearch)
    ));
}

#[test]
fn native_tool_search_frames_pass_through_and_accumulate_natively() {
    for added_status in ["in_progress", "completed"] {
        let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
        let context = test_context(HashMap::new());
        let mut translator = TranslationDispatcher::new(context);
        let events = [
            serde_json::json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "id": "tsc_native",
                    "type": "tool_search_call",
                    "call_id": "call_search",
                    "execution": "client",
                    "arguments": {},
                    "status": added_status
                }
            }),
            serde_json::json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "id": "tsc_native",
                    "type": "tool_search_call",
                    "call_id": "call_search",
                    "execution": "client",
                    "arguments": ["weather", "timezone"],
                    "status": "completed"
                }
            }),
            serde_json::json!({
                "type": "response.completed",
                "response": {"id": "resp_1", "status": "completed", "output": []}
            }),
        ];

        let frames = events
            .iter()
            .flat_map(|event| translate(&mut accumulator, &mut translator, event).frames)
            .collect::<Vec<_>>();
        translator.finish().expect("completed native lifecycle");
        assert_eq!(frames[0].wire.rest["item"]["type"], "tool_search_call");
        assert_eq!(frames[1].wire.rest["item"]["type"], "tool_search_call");

        let payload = accumulator.finalize("test", None);
        let [OutputItem::ToolSearchCall(call)] = payload.output.as_slice() else {
            panic!("native tool_search_call must remain typed");
        };
        assert_eq!(call.arguments, serde_json::json!(["weather", "timezone"]));
    }
}

#[test]
fn oversized_native_tool_search_done_arguments_are_rejected() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::new());
    let mut translator = TranslationDispatcher::new(context);
    let done = serde_json::json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": {
            "id": "tsc_native",
            "type": "tool_search_call",
            "call_id": "call_search",
            "execution": "client",
            "arguments": {"query": "x".repeat(MAX_PENDING_FUNCTION_BYTES)},
            "status": "completed"
        }
    });

    let error = RoundIngestion::translate_line(&mut accumulator, SseLine::parse(&sse(&done)), &mut translator)
        .expect_err("oversized native arguments must fail");
    assert!(error.to_string().contains("function-call SSE exceeded"));
}

#[test]
fn oversized_synthetic_tool_search_done_arguments_are_rejected() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("tool_search".to_owned(), ToolType::ToolSearch)]));
    let mut translator = TranslationDispatcher::new(context);
    let done = serde_json::json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": {
            "id": "fc_search",
            "type": "function_call",
            "call_id": "call_search",
            "name": "tool_search",
            "arguments": format!("{{\"query\":\"{}\"}}", "x".repeat(MAX_PENDING_FUNCTION_BYTES)),
            "status": "completed"
        }
    });

    let error = RoundIngestion::translate_line(&mut accumulator, SseLine::parse(&sse(&done)), &mut translator)
        .expect_err("oversized synthetic arguments must fail");
    assert!(error.to_string().contains("function-call SSE exceeded"));
}

#[test]
fn successful_eof_rejects_unfinished_synthetic_and_native_searches() {
    let synthetic_context = test_context(HashMap::from([("tool_search".to_owned(), ToolType::ToolSearch)]));
    let mut synthetic_accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let mut synthetic = TranslationDispatcher::new(synthetic_context);
    translate(
        &mut synthetic_accumulator,
        &mut synthetic,
        &serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": "fc_search", "type": "function_call", "call_id": "call_search",
                "name": "tool_search", "arguments": "", "status": "in_progress"
            }
        }),
    );
    assert!(synthetic.finish().is_err());

    let native_context = test_context(HashMap::new());
    let mut native_accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let mut native = TranslationDispatcher::new(native_context);
    translate(
        &mut native_accumulator,
        &mut native,
        &serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": "tsc_native", "type": "tool_search_call", "call_id": "call_search",
                "execution": "client", "arguments": {}, "status": "in_progress"
            }
        }),
    );
    assert!(native.finish().is_err());
}

#[test]
fn incomplete_stream_preserves_unfinished_synthetic_search() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("tool_search".to_owned(), ToolType::ToolSearch)]));
    let mut translator = TranslationDispatcher::new(context);
    let mut public_frames = Vec::new();
    for event in [
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": "fc_search", "type": "function_call", "call_id": "call_search",
                "name": "tool_search", "arguments": "", "status": "in_progress"
            }
        }),
        serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "fc_search", "type": "function_call", "call_id": "call_search",
                "name": "tool_search", "arguments": "{\"query\":", "status": "in_progress"
            }
        }),
        serde_json::json!({
            "type": "response.incomplete",
            "response": {"id": "resp_1", "status": "incomplete", "output": []}
        }),
    ] {
        public_frames.extend(translate(&mut accumulator, &mut translator, &event).frames);
    }

    let outcome = translator.finish().expect("aborted lifecycle may remain unfinished");
    assert_eq!(
        outcome.unfinished_tool_search_item_ids,
        HashSet::from(["fc_search".to_owned()])
    );
    let mut payload = accumulator.finalize("test", None);
    outcome
        .normalize_response_output(&mut payload.output, crate::types::event::ResponseStatus::Incomplete)
        .expect("unfinished synthetic call is preserved as incomplete");
    let [OutputItem::ToolSearchCall(call)] = payload.output.as_slice() else {
        panic!("unfinished synthetic call must use the public tool-search shape");
    };
    let added = public_frames
        .iter()
        .find(|frame| frame.event_type == SSEEventType::OutputItemAdded)
        .expect("public added frame");
    assert_eq!(call.id, added.wire.rest["item"]["id"]);
    assert_eq!(call.call_id.as_deref(), added.wire.rest["item"]["call_id"].as_str());
    assert_eq!(call.arguments, serde_json::json!({}));
    assert_eq!(call.status, crate::types::tools::ToolSearchStatus::Incomplete);
    assert!(payload.output[0].to_input_item().is_none());
}

#[test]
fn incomplete_stream_preserves_native_search_and_terminal_item_parity() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::new());
    let mut translator = TranslationDispatcher::new(context);
    let mut public_frames = Vec::new();
    for event in [
        serde_json::json!({
            "type": "response.output_item.added", "output_index": 0,
            "item": {
                "id": "tsc_native", "type": "tool_search_call", "call_id": "call_search",
                "execution": "client", "arguments": {}, "status": "in_progress"
            }
        }),
        serde_json::json!({
            "type": "response.output_item.done", "output_index": 0,
            "item": {
                "id": "tsc_native", "type": "tool_search_call", "call_id": "call_search",
                "execution": "client", "arguments": {"query": "weather"}, "status": "incomplete"
            }
        }),
        serde_json::json!({
            "type": "response.incomplete",
            "response": {
                "id": "resp_1", "status": "incomplete",
                "output": [{
                    "id": "tsc_native", "type": "tool_search_call", "call_id": "call_search",
                    "execution": "client", "arguments": {"query": "weather"}, "status": "incomplete"
                }]
            }
        }),
    ] {
        public_frames.extend(translate(&mut accumulator, &mut translator, &event).frames);
    }

    let outcome = translator.finish().expect("incomplete native lifecycle");
    let mut payload = accumulator.finalize("test", None);
    outcome
        .normalize_response_output(&mut payload.output, crate::types::event::ResponseStatus::Incomplete)
        .expect("incomplete native call remains public");
    let [OutputItem::ToolSearchCall(call)] = payload.output.as_slice() else {
        panic!("native call must remain typed");
    };
    let done = public_frames
        .iter()
        .find(|frame| frame.event_type == SSEEventType::OutputItemDone)
        .expect("public done frame");
    assert_eq!(
        serde_json::to_value(&payload.output[0]).unwrap(),
        done.wire.rest["item"]
    );
    assert_eq!(call.status, crate::types::tools::ToolSearchStatus::Incomplete);
    assert!(payload.output[0].to_input_item().is_none());
}

#[test]
fn aborted_stream_discards_unnamed_search_candidate_with_empty_raw_id() {
    for (terminal_event, terminal_status, response_status) in [
        (
            "response.incomplete",
            "incomplete",
            crate::types::event::ResponseStatus::Incomplete,
        ),
        ("response.failed", "failed", crate::types::event::ResponseStatus::Error),
    ] {
        let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
        let context = test_context(HashMap::from([("tool_search".to_owned(), ToolType::ToolSearch)]));
        let mut translator = TranslationDispatcher::new(context);
        for event in [
            serde_json::json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "id": "", "type": "function_call", "call_id": "call_search",
                    "arguments": "", "status": "in_progress"
                }
            }),
            serde_json::json!({
                "type": terminal_event,
                "response": {"id": "resp_1", "status": terminal_status, "output": []}
            }),
        ] {
            translate(&mut accumulator, &mut translator, &event);
        }

        let outcome = translator
            .finish()
            .expect("aborted lifecycle may leave the call unnamed");
        assert_eq!(outcome.unfinished_tool_search_item_ids.len(), 1);
        let internal_item_id = outcome
            .unfinished_tool_search_item_ids
            .iter()
            .next()
            .expect("accumulator-generated item id");
        assert!(internal_item_id.starts_with("fc_"));

        let mut payload = accumulator.finalize("test", None);
        let [OutputItem::FunctionCall(call)] = payload.output.as_slice() else {
            panic!("unfinished unnamed call must be accumulated as a function call");
        };
        assert!(call.name.is_empty());
        assert_eq!(&call.id, internal_item_id);
        outcome
            .normalize_response_output(&mut payload.output, response_status)
            .expect("unfinished unnamed search candidate is discarded");
        assert!(payload.output.is_empty());
    }
}

#[test]
fn aborted_stream_discards_unfinished_native_search() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::new());
    let mut translator = TranslationDispatcher::new(context);
    for event in [
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": "tsc_native", "type": "tool_search_call", "call_id": "call_search",
                "execution": "client", "arguments": {}, "status": "in_progress"
            }
        }),
        serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "tsc_native", "type": "tool_search_call", "call_id": "call_search",
                "execution": "client", "arguments": {}, "status": "incomplete"
            }
        }),
        serde_json::json!({
            "type": "response.failed",
            "response": {"id": "resp_1", "status": "failed", "output": []}
        }),
    ] {
        translate(&mut accumulator, &mut translator, &event);
    }

    let outcome = translator
        .finish()
        .expect("aborted native lifecycle may remain unfinished");
    assert!(outcome.unfinished_tool_search_item_ids.is_empty());
    let mut payload = accumulator.finalize("test", None);
    outcome
        .normalize_response_output(&mut payload.output, crate::types::event::ResponseStatus::Error)
        .expect("unfinished native call is discarded");
    assert!(payload.output.is_empty());
}

#[test]
fn unresolved_ordinary_function_does_not_become_tool_search_failure() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("echo".to_owned(), ToolType::Function)]));
    let mut translator = TranslationDispatcher::new(context);
    translate(
        &mut accumulator,
        &mut translator,
        &serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": "fc_ordinary", "type": "function_call", "call_id": "call_ordinary",
                "arguments": "", "status": "in_progress"
            }
        }),
    );

    translator
        .finish()
        .expect("ordinary unnamed call is not a search candidate");
}

#[test]
fn snapshot_preserves_unknown_names_and_active_search_override() {
    for active in [false, true] {
        let context = TranslationContext::new(
            HashMap::from([("tool_search".to_owned(), ToolType::Function)]),
            HashSet::new(),
            active,
        );
        assert_eq!(context.tool_type("unknown"), ToolType::Function);
        assert_eq!(
            context.tool_type("tool_search"),
            if active {
                ToolType::ToolSearch
            } else {
                ToolType::Function
            }
        );
    }
}

#[test]
fn unnamed_gateway_calls_release_pending_frames_without_losing_deferral() {
    for kind in [
        ToolType::Mcp,
        ToolType::WebSearch,
        ToolType::FileSearch,
        ToolType::CodeInterpreter,
    ] {
        for resolve_at_arguments_done in [false, true] {
            let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
            let mut dispatcher = TranslationDispatcher::new(test_context(HashMap::from([("lookup".to_owned(), kind)])));
            for (index, id) in [(1, "fc_gateway"), (0, "fc_client")] {
                for event in [
                    serde_json::json!({"type":"response.output_item.added", "output_index":index,
                        "item":{"id":id,"type":"function_call","call_id":id,"arguments":"","status":"in_progress"}}),
                    serde_json::json!({"type":"response.function_call_arguments.delta", "output_index":index,"item_id":id,"delta":"{}"}),
                ] {
                    let result = translate(&mut accumulator, &mut dispatcher, &event);
                    assert!(result.frames.is_empty());
                    assert_eq!(result.defer_from_output_index, Some(index));
                }
            }
            if resolve_at_arguments_done {
                let result = translate(
                    &mut accumulator,
                    &mut dispatcher,
                    &serde_json::json!({
                        "type":"response.function_call_arguments.done", "output_index":1,
                        "item_id":"fc_gateway", "name":"lookup", "arguments":"{}"
                    }),
                );
                assert!(result.frames.is_empty());
                assert_eq!(result.defer_from_output_index, Some(0));
            }
            let gateway_done = translate(
                &mut accumulator,
                &mut dispatcher,
                &serde_json::json!({
                    "type":"response.output_item.done", "output_index":1,
                    "item":{"id":"fc_gateway","type":"function_call","name":"lookup","call_id":"fc_gateway","arguments":"{}","status":"completed"}
                }),
            );
            assert!(gateway_done.frames.is_empty());
            assert_eq!(gateway_done.defer_from_output_index, Some(0));

            let client_done = translate(
                &mut accumulator,
                &mut dispatcher,
                &serde_json::json!({
                    "type":"response.output_item.done", "output_index":0,
                    "item":{"id":"fc_client","type":"function_call","name":"echo","call_id":"fc_client","arguments":"{}","status":"completed"}
                }),
            );
            assert_eq!(client_done.frames.len(), 3);
            assert!(
                client_done
                    .frames
                    .iter()
                    .all(|frame| frame.wire.output_index == Some(0))
            );
            // The gateway's pending buffer is gone, but execution still owns its public lifecycle.
            assert_eq!(client_done.defer_from_output_index, Some(1));
            dispatcher.finish().expect("resolved gateway and client calls");
        }
    }
}

#[test]
fn every_gateway_tool_suppresses_private_events_and_retains_deferral() {
    for kind in [
        ToolType::Mcp,
        ToolType::WebSearch,
        ToolType::FileSearch,
        ToolType::CodeInterpreter,
    ] {
        let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
        let mut dispatcher = TranslationDispatcher::new(test_context(HashMap::from([("lookup".to_owned(), kind)])));
        for event in [
            serde_json::json!({"type":"response.output_item.added", "output_index":3,
                "item":{"id":"fc_1","type":"function_call","name":"lookup","call_id":"call_1","arguments":"","status":"in_progress"}}),
            serde_json::json!({"type":"response.function_call_arguments.delta", "output_index":3,"item_id":"fc_1","delta":"{}"}),
            serde_json::json!({"type":"response.function_call_arguments.done", "output_index":3,"item_id":"fc_1","name":"lookup","arguments":"{}"}),
            serde_json::json!({"type":"response.output_item.done", "output_index":3,
                "item":{"id":"fc_1","type":"function_call","name":"lookup","call_id":"call_1","arguments":"{}","status":"completed"}}),
        ] {
            let result = translate(&mut accumulator, &mut dispatcher, &event);
            assert!(result.frames.is_empty(), "{kind:?} leaked a private event");
            assert_eq!(result.defer_from_output_index, Some(3));
        }
        dispatcher.finish().expect("gateway translation completes");
    }
}

#[test]
fn ordinary_and_namespace_function_translators_preserve_wire_events() {
    for (name, types) in [
        ("unknown", HashMap::new()),
        (
            "tool_search",
            HashMap::from([("tool_search".to_owned(), ToolType::Function)]),
        ),
        (
            "travel.lookup",
            HashMap::from([("travel.lookup".to_owned(), ToolType::CodexNamespace)]),
        ),
    ] {
        let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
        let mut dispatcher = TranslationDispatcher::new(test_context(types));
        for event in [
            serde_json::json!({"type":"response.output_item.added", "output_index":0,
                "item":{"id":"fc_1","type":"function_call","name":name,"call_id":"call_1","arguments":"","status":"in_progress"}}),
            serde_json::json!({"type":"response.function_call_arguments.delta", "output_index":0,"item_id":"fc_1","delta":"{}"}),
            serde_json::json!({"type":"response.function_call_arguments.done", "output_index":0,"item_id":"fc_1","name":name,"arguments":"{}"}),
            serde_json::json!({"type":"response.output_item.done", "output_index":0,
                "item":{"id":"fc_1","type":"function_call","name":name,"call_id":"call_1","arguments":"{}","status":"completed"}}),
        ] {
            let result = translate(&mut accumulator, &mut dispatcher, &event);
            assert_eq!(result.frames.len(), 1);
            assert_eq!(serde_json::to_value(&result.frames[0].wire).unwrap(), event);
            assert_eq!(result.defer_from_output_index, None);
        }
        dispatcher.finish().expect("public function translation completes");
    }
}

#[test]
fn withheld_names_are_rejected_at_every_translation_entry_and_final_projection() {
    let item = serde_json::json!({"id":"fc_1","type":"function_call","name":"hidden","call_id":"call_1","arguments":"{}","status":"completed"});
    for event in [
        serde_json::json!({"type":"response.output_item.added", "output_index":0,"item":item}),
        serde_json::json!({"type":"response.function_call_arguments.done", "output_index":0,"item_id":"fc_1","name":"hidden","arguments":"{}"}),
        serde_json::json!({"type":"response.output_item.done", "output_index":0,"item":item}),
        serde_json::json!({"type":"response.completed", "response":{"id":"resp_1","status":"completed","output":[item]}}),
    ] {
        let context = TranslationContext::new(HashMap::new(), HashSet::from(["hidden".to_owned()]), true);
        let mut dispatcher = TranslationDispatcher::new(context);
        let frame = crate::events::normalize_sse_line(&sse(&event)).expect("normalized event");
        let error = dispatcher
            .translate(frame, None, None)
            .expect_err("withheld name must be rejected before dispatch");
        assert!(matches!(error, ExecutorError::Tool(_)));
    }
    let context = TranslationContext::new(HashMap::new(), HashSet::from(["hidden".to_owned()]), true);
    let mut output = vec![serde_json::from_value(item).unwrap()];
    assert!(
        context
            .normalize_response_output(
                &mut output,
                crate::types::event::ResponseStatus::Completed,
                &HashSet::new()
            )
            .is_err()
    );
}

#[test]
fn public_catalog_distinguishes_inactive_search_from_an_empty_active_catalog() {
    for catalog in [None, Some(Vec::new())] {
        let active = catalog.is_some();
        let context = TranslationContext::default().with_response_metadata(None, None, catalog, None);
        let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
        let mut dispatcher = TranslationDispatcher::new(context);
        let line = r#"data: {"type":"response.created","response":{"id":"upstream","status":"in_progress","tools":[{"type":"function","name":"ordinary"}]}}"#;
        let translated = RoundIngestion::translate_line(&mut accumulator, SseLine::parse(line), &mut dispatcher)
            .unwrap()
            .unwrap();
        let tools = &translated.frames[0].wire.rest["response"]["tools"];
        if active {
            assert_eq!(tools, &serde_json::json!([]));
        } else {
            assert_eq!(tools[0]["name"], "ordinary");
        }
        let mut payload = accumulator.finalize("test", None);
        dispatcher
            .finish()
            .unwrap()
            .normalize_response_payload(&mut payload)
            .unwrap();
        assert_eq!(payload.tools.is_some(), active);
    }
}

#[test]
fn shell_function_arguments_restore_openai_shell_lifecycle() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("shell".to_owned(), ToolType::Shell)]));
    let mut translator = TranslationDispatcher::new(context);
    let events = [
        serde_json::json!({
            "type": "response.output_item.added", "output_index": 0,
            "item": {"id": "fc_shell", "type": "function_call", "call_id": "call_shell",
                "name": "shell", "arguments": "", "status": "in_progress"}
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta", "output_index": 0,
            "item_id": "fc_shell", "call_id": "call_shell",
            "delta": "{\"commands\":[\"pwd\"],\"timeout_ms\":1000}"
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.done", "output_index": 0,
            "item_id": "fc_shell", "call_id": "call_shell", "name": "shell",
            "arguments": "{\"commands\":[\"pwd\"],\"timeout_ms\":1000}"
        }),
        serde_json::json!({
            "type": "response.output_item.done", "output_index": 0,
            "item": {"id": "fc_shell", "type": "function_call", "call_id": "call_shell",
                "name": "shell", "arguments": "{\"commands\":[\"pwd\"],\"timeout_ms\":1000}",
                "status": "completed"}
        }),
    ];

    let frames = events
        .iter()
        .flat_map(|event| translate(&mut accumulator, &mut translator, event).frames)
        .collect::<Vec<_>>();

    assert_eq!(
        frames.iter().map(|frame| frame.event_type).collect::<Vec<_>>(),
        [
            SSEEventType::OutputItemAdded,
            SSEEventType::ShellCallCommandAdded,
            SSEEventType::ShellCallCommandDelta,
            SSEEventType::ShellCallCommandDone,
            SSEEventType::OutputItemDone
        ]
    );
    assert_eq!(frames[0].wire.rest["item"]["type"], "shell_call");
    assert_eq!(frames[0].wire.rest["item"]["id"], "sh_shell");
    assert_eq!(frames[0].wire.rest["item"]["status"], "in_progress");
    assert_eq!(frames[0].wire.rest["item"]["action"]["commands"], serde_json::json!([]));
    assert_eq!(frames[3].wire.rest["command"], "pwd");
    assert_eq!(frames[4].wire.rest["item"]["status"], "completed");
}

#[test]
fn gateway_owned_shell_suppresses_canonical_lifecycle() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("shell".to_owned(), ToolType::Shell)]))
        .with_gateway_owned_names(HashSet::from(["shell".to_owned()]));
    let mut translator = TranslationDispatcher::new(context);
    for event in [
        serde_json::json!({
            "type": "response.output_item.added", "output_index": 0,
            "item": {"id": "fc_shell", "type": "function_call", "call_id": "call_shell",
                "name": "shell", "arguments": "", "status": "in_progress"}
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta", "output_index": 0,
            "item_id": "fc_shell", "delta": "{\"commands\":[\"pwd\"]}"
        }),
        serde_json::json!({
            "type": "response.output_item.done", "output_index": 0,
            "item": {"id": "fc_shell", "type": "function_call", "call_id": "call_shell",
                "name": "shell", "arguments": "{\"commands\":[\"pwd\"]}", "status": "completed"}
        }),
    ] {
        let translated = translate(&mut accumulator, &mut translator, &event);
        assert!(translated.frames.is_empty());
        assert_eq!(translated.defer_from_output_index, Some(0));
    }
}

#[test]
fn shell_commands_stream_before_arguments_done_with_split_escapes_and_reordered_fields() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("shell".to_owned(), ToolType::Shell)]));
    let mut translator = TranslationDispatcher::new(context);
    translate(
        &mut accumulator,
        &mut translator,
        &serde_json::json!({
            "type": "response.output_item.added", "output_index": 2,
            "item": {"id": "fc_shell", "type": "function_call", "call_id": "call_shell",
                "name": "shell", "arguments": "", "status": "in_progress"}
        }),
    );
    let arguments = r#"{"timeout_ms":1000,"metadata":{"commands":["ignored"]},"commands":["echo \"hi\"\n\uD83D\uDE00","","pwd"],"max_output_length":4096}"#;
    let mut frames = Vec::new();
    for ch in arguments.chars() {
        frames.extend(
            translate(
                &mut accumulator,
                &mut translator,
                &serde_json::json!({
                    "type": "response.function_call_arguments.delta", "output_index": 2,
                    "item_id": "fc_shell", "call_id": "call_shell", "delta": ch.to_string()
                }),
            )
            .frames,
        );
    }
    let commands = frames
        .iter()
        .filter(|frame| frame.event_type == SSEEventType::ShellCallCommandDone)
        .map(|frame| frame.wire.rest["command"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(commands, ["echo \"hi\"\n😀", "", "pwd"]);
    assert!(frames.iter().all(|frame| frame.wire.output_index == Some(2)));
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame.event_type == SSEEventType::ShellCallCommandAdded)
            .count(),
        3
    );
    let done = translate(
        &mut accumulator,
        &mut translator,
        &serde_json::json!({
            "type": "response.function_call_arguments.done", "output_index": 2,
            "item_id": "fc_shell", "call_id": "call_shell", "name": "shell", "arguments": arguments
        }),
    );
    assert!(done.frames.is_empty(), "don't repeat completed command events");
}

#[test]
fn malformed_shell_arguments_fail_closed() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([("shell".to_owned(), ToolType::Shell)]));
    let mut translator = TranslationDispatcher::new(context);
    let added = serde_json::json!({
        "type": "response.output_item.added", "output_index": 0,
        "item": {"id": "fc_shell", "type": "function_call", "call_id": "call_shell",
            "name": "shell", "arguments": "", "status": "in_progress"}
    });
    translate(&mut accumulator, &mut translator, &added);
    let done = serde_json::json!({
        "type": "response.function_call_arguments.done", "output_index": 0,
        "item_id": "fc_shell", "call_id": "call_shell", "name": "shell",
        "arguments": "not-json"
    });

    let error = RoundIngestion::translate_line(&mut accumulator, SseLine::parse(&sse(&done)), &mut translator)
        .expect_err("invalid shell action must fail");
    assert!(error.to_string().contains("invalid action arguments"));
}

fn attributed_call_events(name: &str, arguments: &str) -> [Value; 4] {
    [
        serde_json::json!({
            "type": "response.output_item.added", "output_index": 0,
            "item": {"id": "fc_attributed", "type": "function_call", "call_id": "call_attributed",
                "name": name, "arguments": "", "status": "in_progress"}
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta", "output_index": 0,
            "item_id": "fc_attributed", "delta": arguments
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.done", "output_index": 0,
            "item_id": "fc_attributed", "call_id": "call_attributed", "name": name,
            "arguments": arguments
        }),
        serde_json::json!({
            "type": "response.output_item.done", "output_index": 0,
            "item": {"id": "fc_attributed", "type": "function_call", "call_id": "call_attributed",
                "name": name, "arguments": arguments, "status": "completed"}
        }),
    ]
}

#[test]
fn translators_preserve_event_and_item_attribution_independently() {
    let attribution = serde_json::json!({"agent_name": "/root/worker"});
    let event_attribution = serde_json::json!({"agent_name": "/root"});
    for (name, kind, arguments, public_type) in [
        ("lookup", ToolType::Function, "{}", "function_call"),
        ("lookup", ToolType::CodexNamespace, "{}", "function_call"),
        ("raw_echo", ToolType::Custom, r#"{"input":"hello"}"#, "custom_tool_call"),
        ("shell", ToolType::Shell, r#"{"commands":["pwd"]}"#, "shell_call"),
        (
            "tool_search",
            ToolType::ToolSearch,
            r#"{"query":"weather"}"#,
            "tool_search_call",
        ),
    ] {
        for (event_agent, item_agent) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
            let mut translator = TranslationDispatcher::new(test_context(HashMap::from([(name.to_owned(), kind)])));
            let mut lifecycle_count = 0;
            for (index, mut event) in attributed_call_events(name, arguments).into_iter().enumerate() {
                // An unattributed delta after an attributed opening must stay unattributed.
                if event_agent && index != 1 {
                    event["agent"] = event_attribution.clone();
                }
                if item_agent && let Some(item) = event.get_mut("item") {
                    item["agent"] = attribution.clone();
                }
                for frame in translate(&mut accumulator, &mut translator, &event).frames {
                    let wire = serde_json::to_value(&frame.wire).unwrap();
                    assert_eq!(wire.get("agent"), event.get("agent"), "{name}: event attribution");
                    if let Some(item) = wire.get("item") {
                        lifecycle_count += 1;
                        assert_eq!(item["type"], public_type);
                        assert_eq!(
                            item.get("agent"),
                            item_agent.then_some(&attribution),
                            "{name}: item attribution"
                        );
                    }
                }
            }
            assert_eq!(lifecycle_count, 2, "{name}: added and done snapshots");
        }
    }
}

#[test]
fn buffered_translation_preserves_each_source_events_attribution() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let mut translator =
        TranslationDispatcher::new(test_context(HashMap::from([("raw_echo".to_owned(), ToolType::Custom)])));
    let mut events = attributed_call_events("raw_echo", r#"{"input":"hello"}"#);
    events[0]["item"].as_object_mut().unwrap().remove("name");
    events[0]["agent"] = serde_json::json!({"agent_name": "/root"});
    events[0]["item"]["agent"] = serde_json::json!({"agent_name": "/root/worker"});
    assert!(
        translate(&mut accumulator, &mut translator, &events[0])
            .frames
            .is_empty()
    );
    assert!(
        translate(&mut accumulator, &mut translator, &events[1])
            .frames
            .is_empty()
    );
    // The resolving event omits attribution. It must not overwrite the buffered opening.
    let frames = translate(&mut accumulator, &mut translator, &events[2]).frames;
    let added = serde_json::to_value(&frames[0].wire).unwrap();
    assert_eq!(added["agent"], events[0]["agent"]);
    assert_eq!(added["item"]["agent"], events[0]["item"]["agent"]);
    assert!(frames.iter().skip(1).all(|frame| frame.wire.agent.is_none()));
    assert!(
        frames
            .iter()
            .any(|frame| frame.event_type == SSEEventType::CustomToolCallInputDelta)
    );
    // An authoritative completion can omit item attribution; do not fill it from earlier events.
    let frames = translate(&mut accumulator, &mut translator, &events[3]).frames;
    let done = serde_json::to_value(&frames.last().unwrap().wire).unwrap();
    assert!(done.get("agent").is_none());
    assert!(done["item"].get("agent").is_none());
}

fn call_lifecycle_events(index: u32, id: &str, call_id: &str, name: &str, arguments: &str) -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": index,
            "item": {
                "id": id, "type": "function_call", "call_id": call_id,
                "name": name, "arguments": "", "status": "in_progress"
            }
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta",
            "output_index": index, "item_id": id, "call_id": call_id, "delta": arguments
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.done",
            "output_index": index, "item_id": id, "call_id": call_id, "name": name, "arguments": arguments
        }),
        serde_json::json!({
            "type": "response.output_item.done",
            "output_index": index,
            "item": {
                "id": id, "type": "function_call", "call_id": call_id,
                "name": name, "arguments": arguments, "status": "completed"
            }
        }),
    ]
}

fn message_lifecycle_events(index: u32, id: &str, text: &str) -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": index,
            "item": {"id": id, "type": "message", "role": "assistant", "status": "in_progress", "content": []}
        }),
        serde_json::json!({
            "type": "response.output_text.delta",
            "output_index": index, "item_id": id, "content_index": 0, "delta": text
        }),
        serde_json::json!({
            "type": "response.output_text.done",
            "output_index": index, "item_id": id, "content_index": 0, "text": text
        }),
        serde_json::json!({
            "type": "response.output_item.done",
            "output_index": index,
            "item": {
                "id": id, "type": "message", "role": "assistant", "status": "completed",
                "content": [{"type": "output_text", "text": text, "annotations": []}]
            }
        }),
    ]
}

#[test]
fn single_client_call_suppresses_excess_calls_and_shifts_later_indexes() {
    for (name, kind, arguments, public_type) in [
        ("lookup", ToolType::Function, "{}", "function_call"),
        ("lookup", ToolType::CodexNamespace, "{}", "function_call"),
        ("raw_echo", ToolType::Custom, r#"{"input":"hello"}"#, "custom_tool_call"),
        ("shell", ToolType::Shell, r#"{"commands":["pwd"]}"#, "shell_call"),
        (
            "tool_search",
            ToolType::ToolSearch,
            r#"{"query":"weather"}"#,
            "tool_search_call",
        ),
    ] {
        let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
        let context =
            test_context(HashMap::from([(name.to_owned(), kind)])).with_client_call_policy(ClientCallPolicy::Single);
        let mut translator = TranslationDispatcher::new(context);

        let mut events = call_lifecycle_events(0, "fc_first", "call_first", name, arguments);
        events.extend(call_lifecycle_events(1, "fc_second", "call_second", name, arguments));
        events.extend(message_lifecycle_events(2, "msg_after", "done"));
        events.push(serde_json::json!({
            "type": "response.completed",
            "response": {"id": "resp_1", "status": "completed", "output": []}
        }));

        let frames: Vec<_> = events
            .iter()
            .flat_map(|event| translate(&mut accumulator, &mut translator, event).frames)
            .collect();
        let outcome = translator.finish().expect("finish single-call round");
        let mut payload = accumulator.finalize("test", None);
        outcome.normalize_response_payload(&mut payload).unwrap();

        assert!(
            !frames
                .iter()
                .any(|frame| serde_json::to_string(&frame.wire).unwrap().contains("call_second")),
            "{name}: dropped second call must emit no stream frames"
        );
        let added_items: Vec<(u64, String)> = frames
            .iter()
            .filter(|frame| frame.event_type == SSEEventType::OutputItemAdded)
            .map(|frame| {
                (
                    frame.wire.output_index.expect("output_index"),
                    frame.wire.rest["item"]["type"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(
            added_items,
            vec![(0, public_type.to_owned()), (1, "message".to_owned())],
            "{name}: message output_index must shift contiguously to 1"
        );
        assert!(
            frames
                .iter()
                .filter(|frame| frame.wire.rest.get("item_id").and_then(Value::as_str) == Some("msg_after"))
                .all(|frame| frame.wire.output_index == Some(1)),
            "{name}: all message delta/done frames must shift to output_index 1"
        );
        assert_eq!(payload.output.len(), 2, "{name}: payload keeps first call + message");
        assert!(matches!(payload.output[1], OutputItem::Message(_)));
    }
}

#[test]
fn single_client_call_suppresses_native_custom_shell_and_tool_search_calls() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = TranslationContext::default().with_client_call_policy(ClientCallPolicy::Single);
    let mut translator = TranslationDispatcher::new(context);

    let mut events = call_lifecycle_events(0, "fc_first", "call_first", "lookup", "{}");
    events.extend([
        serde_json::json!({
            "type": "response.output_item.added", "output_index": 1,
            "item": {"id": "ctc_drop", "type": "custom_tool_call", "call_id": "call_custom_drop", "name": "patch", "input": "", "status": "in_progress"}
        }),
        serde_json::json!({
            "type": "response.custom_tool_call_input.delta", "output_index": 1, "item_id": "ctc_drop", "delta": "hi"
        }),
        serde_json::json!({
            "type": "response.custom_tool_call_input.done", "output_index": 1, "item_id": "ctc_drop", "input": "hi"
        }),
        serde_json::json!({
            "type": "response.output_item.done", "output_index": 1,
            "item": {"id": "ctc_drop", "type": "custom_tool_call", "call_id": "call_custom_drop", "name": "patch", "input": "hi", "status": "completed"}
        }),
        serde_json::json!({
            "type": "response.output_item.added", "output_index": 2,
            "item": {"id": "sh_drop", "type": "shell_call", "call_id": "call_shell_drop", "action": {"commands": []}, "status": "in_progress"}
        }),
        serde_json::json!({
            "type": "response.shell_call_command.added", "output_index": 2, "item_id": "sh_drop", "command_index": 0, "command": "pwd"
        }),
        serde_json::json!({
            "type": "response.shell_call_command.done", "output_index": 2, "item_id": "sh_drop", "command_index": 0, "command": "pwd"
        }),
        serde_json::json!({
            "type": "response.output_item.done", "output_index": 2,
            "item": {"id": "sh_drop", "type": "shell_call", "call_id": "call_shell_drop", "action": {"commands": ["pwd"]}, "status": "completed"}
        }),
        serde_json::json!({
            "type": "response.output_item.added", "output_index": 3,
            "item": {"id": "tsc_drop", "type": "tool_search_call", "call_id": "call_search_drop", "execution": "client", "arguments": {}, "status": "in_progress"}
        }),
        serde_json::json!({
            "type": "response.output_item.done", "output_index": 3,
            "item": {"id": "tsc_drop", "type": "tool_search_call", "call_id": "call_search_drop", "execution": "client", "arguments": ["weather"], "status": "completed"}
        }),
    ]);
    events.extend(message_lifecycle_events(4, "msg_tail", "only first kept"));
    events.push(serde_json::json!({
        "type": "response.completed",
        "response": {"id": "resp_native", "status": "completed", "output": []}
    }));

    let frames: Vec<_> = events
        .iter()
        .flat_map(|event| translate(&mut accumulator, &mut translator, event).frames)
        .collect();
    let outcome = translator.finish().expect("finish native suppression round");
    let mut payload = accumulator.finalize("test", None);
    outcome.normalize_response_payload(&mut payload).unwrap();

    for dropped in ["call_custom_drop", "call_shell_drop", "call_search_drop"] {
        assert!(
            !frames
                .iter()
                .any(|frame| serde_json::to_string(&frame.wire).unwrap().contains(dropped)),
            "dropped native call {dropped} leaked into stream"
        );
    }
    let added: Vec<(u64, &str)> = frames
        .iter()
        .filter(|frame| frame.event_type == SSEEventType::OutputItemAdded)
        .map(|frame| {
            (
                frame.wire.output_index.expect("output_index"),
                frame.wire.rest["item"]["type"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(added, vec![(0, "function_call"), (1, "message")]);
    assert_eq!(payload.output.len(), 2);
}

#[test]
fn single_client_call_defers_later_frames_behind_unnamed_call_and_resolves_in_order() {
    for (first_name, expect_second_kept) in [("client_first", false), ("web_search", true)] {
        let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
        let context = TranslationContext::new(
            HashMap::from([("web_search".to_owned(), ToolType::WebSearch)]),
            HashSet::new(),
            false,
        )
        .with_gateway_owned_names(HashSet::from(["web_search".to_owned()]))
        .with_client_call_policy(ClientCallPolicy::Single);
        let mut translator = TranslationDispatcher::new(context);

        // Item 0 arrives unnamed; items 1 (client call) and 2 (message) arrive before item 0 resolves.
        let mut events = vec![serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {"id": "fc_0", "type": "function_call", "call_id": "call_0", "arguments": "", "status": "in_progress"}
        })];
        events.extend(call_lifecycle_events(1, "fc_1", "call_1", "client_second", "{}"));
        events.extend(message_lifecycle_events(2, "msg_2", "tail"));
        events.push(serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {"id": "fc_0", "type": "function_call", "call_id": "call_0", "name": first_name, "arguments": "{}", "status": "completed"}
        }));

        let mut frames = Vec::new();
        for (step, event) in events.iter().enumerate() {
            let translated = translate(&mut accumulator, &mut translator, event);
            if step < events.len() - 1 {
                assert!(
                    translated.frames.is_empty(),
                    "{first_name}: frames after unnamed index 0 must wait until index 0 resolves"
                );
            }
            frames.extend(translated.frames);
        }
        let added: Vec<(u64, &str)> = frames
            .iter()
            .filter(|frame| frame.event_type == SSEEventType::OutputItemAdded)
            .map(|frame| {
                (
                    frame.wire.output_index.expect("output_index"),
                    frame.wire.rest["item"]["id"].as_str().unwrap(),
                )
            })
            .collect();
        if expect_second_kept {
            assert_eq!(added, vec![(1, "fc_1"), (2, "msg_2")]);
            assert_eq!(translator.defer_from_output_index(), Some(0));
        } else {
            assert_eq!(added, vec![(0, "fc_0"), (1, "msg_2")]);
            assert_eq!(translator.defer_from_output_index(), None);
        }
    }
}

#[test]
fn single_client_call_shifts_gateway_defer_window_after_dropped_client_call() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = TranslationContext::new(
        HashMap::from([("web_search".to_owned(), ToolType::WebSearch)]),
        HashSet::new(),
        false,
    )
    .with_gateway_owned_names(HashSet::from(["web_search".to_owned()]))
    .with_client_call_policy(ClientCallPolicy::Single);
    let mut translator = TranslationDispatcher::new(context);

    for event in call_lifecycle_events(0, "fc_keep", "call_keep", "get_weather", "{}") {
        translate(&mut accumulator, &mut translator, &event);
    }
    for event in call_lifecycle_events(1, "fc_drop", "call_drop", "get_timezone", "{}") {
        assert!(translate(&mut accumulator, &mut translator, &event).frames.is_empty());
    }
    let gateway_added = serde_json::json!({
        "type": "response.output_item.added",
        "output_index": 2,
        "item": {"id": "fc_ws", "type": "function_call", "call_id": "call_ws", "name": "web_search", "arguments": "", "status": "in_progress"}
    });
    let gateway_translation = translate(&mut accumulator, &mut translator, &gateway_added);
    assert!(gateway_translation.frames.is_empty());
    // Upstream gateway call at index 2 becomes public index 1 after index 1 was dropped.
    assert_eq!(gateway_translation.defer_from_output_index, Some(1));

    let msg_added = message_lifecycle_events(3, "msg_tail", "after")[0].clone();
    let msg_translation = translate(&mut accumulator, &mut translator, &msg_added);
    assert_eq!(msg_translation.defer_from_output_index, Some(1));
    assert_eq!(msg_translation.frames[0].wire.output_index, Some(2));
}

#[test]
fn single_client_call_interleaved_index_1_before_0_uses_canonical_index_order() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = test_context(HashMap::from([
        ("get_weather".to_owned(), ToolType::Function),
        ("get_time".to_owned(), ToolType::Function),
    ]))
    .with_client_call_policy(ClientCallPolicy::Single);
    let mut translator = TranslationDispatcher::new(context);

    let call_1 = call_lifecycle_events(1, "fc_1", "call_1", "get_time", r#"{"city":"Tokyo"}"#);
    let call_0 = call_lifecycle_events(0, "fc_0", "call_0", "get_weather", r#"{"city":"Paris"}"#);
    let msg_2 = message_lifecycle_events(2, "msg_2", "tail");

    // Index 1 arrives first; its frames must wait behind unseen index 0.
    let t_added_1 = translate(&mut accumulator, &mut translator, &call_1[0]);
    assert!(t_added_1.frames.is_empty());
    assert_eq!(t_added_1.defer_from_output_index, Some(0));
    let t_delta_1 = translate(&mut accumulator, &mut translator, &call_1[1]);
    assert!(t_delta_1.frames.is_empty());
    assert_eq!(t_delta_1.defer_from_output_index, Some(0));

    // Once index 0 arrives, index 0 is admitted at output_index 0 and deferred index 1 is dropped.
    let mut frames = Vec::new();
    let t_added_0 = translate(&mut accumulator, &mut translator, &call_0[0]);
    assert_eq!(t_added_0.defer_from_output_index, None);
    frames.extend(t_added_0.frames);
    for event in [
        &call_0[1], &call_1[2], &call_1[3], &msg_2[0], &msg_2[1], &call_0[2], &call_0[3], &msg_2[2], &msg_2[3],
    ] {
        frames.extend(translate(&mut accumulator, &mut translator, event).frames);
    }
    let completed = serde_json::json!({
        "type": "response.completed",
        "response": {"id": "resp_interleaved", "status": "completed", "output": []}
    });
    frames.extend(translate(&mut accumulator, &mut translator, &completed).frames);

    assert!(
        !frames
            .iter()
            .any(|frame| serde_json::to_string(&frame.wire).unwrap().contains("call_1")),
        "dropped index-1 call must never leak into streamed frames"
    );
    let added: Vec<(u64, &str)> = frames
        .iter()
        .filter(|frame| frame.event_type == SSEEventType::OutputItemAdded)
        .map(|frame| {
            (
                frame.wire.output_index.expect("output_index"),
                frame.wire.rest["item"]["id"].as_str().unwrap(),
            )
        })
        .collect();
    let done: Vec<(u64, &str)> = frames
        .iter()
        .filter(|frame| frame.event_type == SSEEventType::OutputItemDone)
        .map(|frame| {
            (
                frame.wire.output_index.expect("output_index"),
                frame.wire.rest["item"]["id"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(added, vec![(0, "fc_0"), (1, "msg_2")]);
    assert_eq!(done, vec![(0, "fc_0"), (1, "msg_2")]);

    let outcome = translator.finish().expect("finish round");
    let mut payload = accumulator.finalize("test", None);
    outcome.normalize_response_payload(&mut payload).unwrap();
    assert_eq!(payload.output.len(), 2);
    assert!(matches!(&payload.output[0], OutputItem::FunctionCall(call) if call.call_id == "call_0"));
    assert!(matches!(&payload.output[1], OutputItem::Message(_)));
}

#[test]
fn single_client_call_out_of_order_native_call_and_lenient_eof_gap_agree_with_payload() {
    // 1. Native custom_tool_call at index 1 arriving before named function_call at index 0: index 0 wins.
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = TranslationContext::default().with_client_call_policy(ClientCallPolicy::Single);
    let mut translator = TranslationDispatcher::new(context);
    let native_events = [
        serde_json::json!({
            "type": "response.output_item.added", "output_index": 1,
            "item": {"id": "ctc_1", "type": "custom_tool_call", "call_id": "call_native_1", "name": "patch", "input": "", "status": "in_progress"}
        }),
        serde_json::json!({
            "type": "response.output_item.done", "output_index": 1,
            "item": {"id": "ctc_1", "type": "custom_tool_call", "call_id": "call_native_1", "name": "patch", "input": "hi", "status": "completed"}
        }),
    ];
    let mut frames = Vec::new();
    for event in &native_events {
        assert!(translate(&mut accumulator, &mut translator, event).frames.is_empty());
    }
    for event in call_lifecycle_events(0, "fc_0", "call_fn_0", "lookup", "{}") {
        frames.extend(translate(&mut accumulator, &mut translator, &event).frames);
    }
    assert!(
        !frames
            .iter()
            .any(|frame| serde_json::to_string(&frame.wire).unwrap().contains("call_native_1"))
    );
    let outcome = translator.finish().expect("finish native out-of-order round");
    accumulator.finish_stream().unwrap();
    let mut payload = accumulator.finalize("test", None);
    outcome.normalize_response_payload(&mut payload).unwrap();
    assert!(matches!(payload.output.as_slice(), [OutputItem::FunctionCall(call)] if call.call_id == "call_fn_0"));

    // 2. Lenient EOF with permanent gap at index 0 (only indexes 1 and 2 arrive, no response.completed):
    // flush_pending drains in canonical output_index order so index 1 is kept and index 2 is dropped.
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = TranslationContext::default().with_client_call_policy(ClientCallPolicy::Single);
    let mut translator = TranslationDispatcher::new(context);
    for event in call_lifecycle_events(2, "fc_2", "call_2", "second", "{}")
        .into_iter()
        .chain(call_lifecycle_events(1, "fc_1", "call_1", "first", "{}"))
    {
        assert!(translate(&mut accumulator, &mut translator, &event).frames.is_empty());
    }
    let flushed = translator
        .flush_pending()
        .expect("flush pending")
        .expect("deferred frames present");
    assert_eq!(flushed.defer_from_output_index, None);
    assert!(
        !flushed
            .frames
            .iter()
            .any(|frame| serde_json::to_string(&frame.wire).unwrap().contains("call_2"))
    );
    assert!(flushed.frames.iter().any(
        |frame| frame.event_type == SSEEventType::OutputItemDone && frame.wire.rest["item"]["call_id"] == "call_1"
    ));
    let outcome = translator.finish().expect("finish gap round");
    accumulator.finish_stream().unwrap();
    let mut payload = accumulator.finalize("test", None);
    outcome.normalize_response_payload(&mut payload).unwrap();
    assert!(matches!(payload.output.as_slice(), [OutputItem::FunctionCall(call)] if call.call_id == "call_1"));
}

#[test]
fn single_client_call_out_of_order_client_before_gateway_preserves_defer_window_and_order() {
    let mut accumulator = ResponseAccumulator::with_validation(Validation::Lenient);
    let context = TranslationContext::new(
        HashMap::from([("web_search".to_owned(), ToolType::WebSearch)]),
        HashSet::new(),
        false,
    )
    .with_gateway_owned_names(HashSet::from(["web_search".to_owned()]))
    .with_client_call_policy(ClientCallPolicy::Single);
    let mut translator = TranslationDispatcher::new(context);

    // Client calls at indexes 2 and 1 arrive before gateway call at index 0.
    for event in call_lifecycle_events(2, "fc_2", "call_drop", "get_time", "{}")
        .into_iter()
        .chain(call_lifecycle_events(1, "fc_1", "call_keep", "get_weather", "{}"))
    {
        assert!(translate(&mut accumulator, &mut translator, &event).frames.is_empty());
    }
    let gateway_events = call_lifecycle_events(0, "fc_ws", "call_ws", "web_search", r#"{"queries":["paris"]}"#);
    let first = translate(&mut accumulator, &mut translator, &gateway_events[0]);
    assert_eq!(first.defer_from_output_index, Some(0));
    assert!(
        !first
            .frames
            .iter()
            .any(|frame| serde_json::to_string(&frame.wire).unwrap().contains("call_drop"))
    );
    let added: Vec<(u64, &str)> = first
        .frames
        .iter()
        .filter(|frame| frame.event_type == SSEEventType::OutputItemAdded)
        .map(|frame| {
            (
                frame.wire.output_index.expect("output_index"),
                frame.wire.rest["item"]["call_id"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(added, vec![(1, "call_keep")]);
}
