use super::*;
use crate::executor::relay::RelayLimits;
use crate::executor::response_budget::{RETAINED_CONTAINER_OVERHEAD_BYTES, RetainedSize};
use crate::executor::upstream::tests::request_context;
use crate::executor::upstream::{UpstreamBody, decode_upstream};
use crate::tool::ToolType;
use crate::types::io::OutputItem;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

fn line(event: &Value) -> String {
    format!("data: {event}")
}

fn search_context() -> TranslationContext {
    TranslationContext::new(
        HashMap::from([("tool_search".to_owned(), ToolType::ToolSearch)]),
        HashSet::from(["hidden".to_owned()]),
        true,
    )
}

#[tokio::test]
async fn only_a_sampled_empty_stop_completion_materializes_a_message() {
    for (settings, status, output_tokens, expected_items) in [
        (json!({"stop":["END"]}), "completed", 1, 1),
        (json!({"stop_token_ids":[7]}), "completed", 1, 1),
        (json!({}), "completed", 1, 0),
        (json!({"stop":null, "stop_token_ids":[]}), "completed", 1, 0),
        (json!({"stop":"END"}), "completed", 0, 0),
        (json!({"stop":"END"}), "incomplete", 1, 0),
        (json!({"stop":"END"}), "failed", 1, 0),
    ] {
        let mut ctx = request_context();
        ctx.enriched_request.extra = serde_json::from_value(settings.clone()).unwrap();
        ctx.original_request.extra.clone_from(&ctx.enriched_request.extra);
        let context = TranslationContext::default().with_request_fields(&ctx.original_request);
        let mut agent = AgentPipeline::new(ctx, None, StreamRelay::detached(), None);
        let mut terminal = json!({"id":"upstream","status":status,"output":[],
            "usage":{"input_tokens":2,"output_tokens":output_tokens,"total_tokens":2+output_tokens,
                     "input_tokens_details":{"cached_tokens":0},"output_tokens_details":{"reasoning_tokens":0}}});
        if status == "failed" {
            terminal["error"] = json!({"code":"server_error","message":"failed"});
        } else if status == "incomplete" {
            terminal["incomplete_details"] = json!({"reason":"max_output_tokens"});
        }
        let events = [
            json!({"type":"response.created","response":{"id":"upstream","status":"in_progress"}}),
            json!({"type":"response.in_progress","response":{"id":"upstream","status":"in_progress"}}),
            json!({"type":format!("response.{status}"),"response":terminal}),
        ];
        let budget = ExecutorResponseBudget::with_limit(4096);
        let result = agent
            .run_with_stream_body(
                futures::stream::iter(events.iter().map(|event| Ok(line(event)))),
                Validation::Strict,
                context,
                &ToolRegistry::default(),
                0,
                Some(budget.clone()),
            )
            .await
            .unwrap();
        assert_eq!(
            result.output.len(),
            expected_items,
            "{settings} {status} {output_tokens}"
        );
        if expected_items == 1 {
            let [OutputItem::Message(message)] = result.output.as_slice() else {
                panic!("expected a single assistant message")
            };
            assert_eq!(message.role, "assistant");
            assert!(message.content.is_empty());
            assert_eq!(
                budget.used(),
                RETAINED_CONTAINER_OVERHEAD_BYTES + "upstream".len() + result.output[0].retained_bytes()
            );
            // Split execution persists the stream its caller already delivered.
            let (ctx, _) = agent.into_parts();
            let wire = events.iter().map(line).collect::<Vec<_>>().join("\n");
            let (replayed, _) = decode_upstream(ctx, UpstreamBody::Sse(&wire)).await.unwrap();
            assert!(replayed.output.is_empty());
        }
    }
}

#[tokio::test]
async fn steering_wakes_an_idle_stream_at_a_completed_item_boundary() {
    let (sink, _events) = ResponseEventSink::channel(4096);
    let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
    agent.steering = Some(sink.clone());
    let item = json!({"type":"function_call", "id":"fc_1", "call_id":"call_1", "name":"lookup",
        "arguments":"{}", "status":"completed"});
    let events = [
        json!({"type":"response.created", "response":{"id":"upstream", "status":"in_progress", "temperature":0.6}}),
        json!({"type":"response.in_progress", "response":{"id":"upstream", "status":"in_progress"}}),
        json!({"type":"response.output_item.added", "output_index":0, "item":item}),
        json!({"type":"response.output_item.done", "output_index":0, "item":item}),
    ];
    let body = futures::stream::iter(events.iter().map(|event| Ok(line(event)))).chain(futures::stream::pending());
    let registry = ToolRegistry::default();
    let mut run = Box::pin(agent.run_with_stream_body(
        body,
        Validation::Strict,
        TranslationContext::default(),
        &registry,
        0,
        None,
    ));
    assert!(futures::poll!(run.as_mut()).is_pending());
    sink.request_steering_boundary();
    let payload = run.await.unwrap();
    assert_eq!(payload.status, "incomplete");
    assert_eq!(payload.incomplete_details.unwrap().reason.as_deref(), Some("steered"));
    assert_eq!(payload.output.len(), 1);
    assert_eq!(payload.standard_fields.sampling.temperature, Some(0.6));
}

#[tokio::test]
async fn steering_drains_all_open_items_before_dropping_the_upstream_body() {
    let (sink, _events) = ResponseEventSink::channel(4096);
    sink.request_steering_boundary();
    let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
    agent.steering = Some(sink);
    let item = |index| {
        if index == 0 {
            json!({"type":"function_call", "id":"fc_0", "call_id":"call_0",
            "name":"lookup", "arguments":"{}", "status":"completed"})
        } else {
            json!({"type":"code_interpreter_call", "id":"ci_1", "container_id":"container_1",
            "code":"print(42)", "outputs":[{"type":"logs", "logs":"42"}], "status":"completed"})
        }
    };
    let mut hosted_open = item(1);
    hosted_open["status"] = json!("in_progress");
    hosted_open["outputs"] = json!([]);
    let events = [
        json!({"type":"response.created", "response":{"id":"upstream", "status":"in_progress"}}),
        json!({"type":"response.in_progress", "response":{"id":"upstream", "status":"in_progress"}}),
        json!({"type":"response.output_item.added", "output_index":0, "item":item(0)}),
        json!({"type":"response.output_item.added", "output_index":1, "item":hosted_open}),
        json!({"type":"response.output_item.done", "output_index":0, "item":item(0)}),
        json!({"type":"response.output_item.done", "output_index":1, "item":item(1)}),
    ];
    let polled = AtomicUsize::new(0);
    let body = futures::stream::iter(events.iter().map(|event| Ok(line(event))))
        .chain(futures::stream::once(async {
            Err(ExecutorError::StreamError("must not start another item".to_owned()))
        }))
        .inspect(|_| {
            polled.fetch_add(1, Ordering::SeqCst);
        });
    let payload = agent
        .run_with_stream_body(
            body,
            Validation::Strict,
            TranslationContext::default(),
            &ToolRegistry::default(),
            0,
            None,
        )
        .await
        .unwrap();
    assert_eq!(polled.load(Ordering::SeqCst), events.len());
    assert_eq!(payload.status, "incomplete");
    assert_eq!(serde_json::to_value(payload.output).unwrap(), json!([item(0), item(1)]));
}

#[tokio::test]
async fn live_delivery_applies_backpressure_and_disconnect_stops_input() {
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    let mut agent = AgentPipeline::new(
        request_context(),
        None,
        StreamRelay::client(sender, RelayLimits::default()),
        None,
    );
    let polled = AtomicUsize::new(0);
    let body = futures::stream::iter([
        Ok(line(
            &json!({"type":"response.created","response":{"id":"upstream","status":"in_progress"}}),
        )),
        Ok(line(
            &json!({"type":"response.in_progress","response":{"id":"upstream","status":"in_progress"}}),
        )),
        Err(ExecutorError::StreamError("must not read ahead".to_owned())),
    ])
    .inspect(|_| {
        polled.fetch_add(1, Ordering::SeqCst);
    });
    let registry = ToolRegistry::default();
    let mut run = Box::pin(agent.run_with_stream_body(
        body,
        Validation::Lenient,
        TranslationContext::default(),
        &registry,
        0,
        None,
    ));
    assert!(futures::poll!(run.as_mut()).is_pending());
    assert_eq!(
        polled.load(Ordering::SeqCst),
        2,
        "full sender blocks further upstream reads"
    );
    let first = receiver
        .try_recv()
        .expect("created is delivered before upstream EOF")
        .into_frame();
    assert!(first.content.contains("resp_test"));
    drop(receiver);
    let error = run.await.expect_err("disconnect fails the runner");
    assert!(error.to_string().contains("stream receiver closed"));
    assert_eq!(polled.load(Ordering::SeqCst), 2);
    assert!(agent.round.is_some(), "failed input must not be finalized");
}

#[tokio::test]
async fn gateway_sequence_and_lifecycle_survive_rounds_while_items_start_fresh() {
    let (sender, mut receiver) = tokio::sync::mpsc::channel(16);
    let mut agent = AgentPipeline::new(
        request_context(),
        None,
        StreamRelay::client(sender, RelayLimits::default()),
        None,
    );
    let registry = ToolRegistry::default();
    for round in 0..2 {
        let item = json!({"id":format!("fc_{round}"),"type":"function_call","call_id":format!("call_{round}"),"name":"echo","arguments":"{}","status":"completed"});
        let events = [
            json!({"type":"response.created","response":{"id":"upstream","status":"in_progress"}}),
            json!({"type":"response.in_progress","response":{"id":"upstream","status":"in_progress"}}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{"id":"upstream","status":"completed","output":[item]}}),
        ];
        let result = agent
            .run_with_stream_body(
                futures::stream::iter(events.iter().map(|event| Ok(line(event)))),
                Validation::Lenient,
                TranslationContext::default(),
                &registry,
                round,
                None,
            )
            .await
            .unwrap();
        assert_eq!(result.id, "resp_test");
        assert_eq!(result.output.len(), 1, "each round owns fresh item slots");
        assert!(!agent.relay.has_deferred());
        assert!(agent.round.is_none());
    }
    let mut events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        let event = event.into_frame();
        events.push(event);
    }
    assert_eq!(
        events.iter().map(|event| event.sequence_number).collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
    let indices = events
        .iter()
        .filter_map(|event| {
            event
                .content
                .lines()
                .find_map(|line| crate::events::normalize_sse_line(line).and_then(|frame| frame.wire.output_index))
        })
        .collect::<Vec<_>>();
    assert_eq!(indices, [0, 1]);
}

#[tokio::test]
async fn json_and_sse_preserve_the_same_terminal_metadata_and_request_ids() {
    for status in ["completed", "incomplete", "failed"] {
        let response = json!({"id":"upstream","status":status,"output":[],"error":{"code":"test","message":"detail"},"incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}});
        let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
        let mut from_json = serde_json::to_value(
            agent
                .run_with_json_body(
                    &response.to_string(),
                    Validation::Strict,
                    TranslationContext::default(),
                    None,
                )
                .unwrap(),
        )
        .unwrap();
        let events = [
            json!({"type":"response.created","response":{"id":"upstream","status":"in_progress"}}),
            json!({"type":"response.in_progress","response":{"id":"upstream","status":"in_progress"}}),
            json!({"type":format!("response.{status}"),"response":response}),
        ];
        let result = agent
            .run_with_stream_body(
                futures::stream::iter(events.iter().map(|event| Ok(line(event)))),
                Validation::Strict,
                TranslationContext::default(),
                &ToolRegistry::default(),
                0,
                None,
            )
            .await
            .unwrap();
        let mut from_sse = serde_json::to_value(result).unwrap();
        from_json.as_object_mut().unwrap().remove("created_at");
        from_sse.as_object_mut().unwrap().remove("created_at");
        assert_eq!(from_json, from_sse);
        assert_eq!(from_json["id"], "resp_test");
    }
}

#[test]
fn json_preserves_nonterminal_status_and_strict_validation_rejects_it() {
    let body = r#"{"id":"upstream","status":"in_progress","output":[]}"#;
    let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
    assert_eq!(
        agent
            .run_with_json_body(body, Validation::Lenient, TranslationContext::default(), None)
            .unwrap()
            .status,
        "in_progress"
    );
    assert!(
        agent
            .run_with_json_body(body, Validation::Strict, TranslationContext::default(), None)
            .unwrap_err()
            .to_string()
            .contains("is not terminal")
    );
}

#[test]
fn json_search_validation_precedes_lenient_item_loading() {
    for item in [
        json!({"type":"function_call","name":"tool_search","arguments":"{}","status":"completed"}),
        json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":"hidden","arguments":"{}","status":"completed"}),
    ] {
        let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
        let body = json!({"id":"upstream","status":"completed","output":[item]}).to_string();
        assert!(
            agent
                .run_with_json_body(&body, Validation::Lenient, search_context(), None)
                .is_err()
        );
    }
}

#[test]
fn json_search_projection_handles_completed_and_aborted_calls() {
    for status in ["completed", "incomplete", "failed"] {
        let (arguments, call_status) = if status == "completed" {
            ("[\"weather\"]", "completed")
        } else {
            ("{\"query\":", "in_progress")
        };
        let body = json!({"id":"upstream","status":status,"output":[{"type":"function_call","id":"fc_1","call_id":"call_1","name":"tool_search","arguments":arguments,"status":call_status}]}).to_string();
        let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
        let payload = agent
            .run_with_json_body(&body, Validation::Lenient, search_context(), None)
            .unwrap();
        let output = serde_json::to_value(payload.output).unwrap();
        if status == "failed" {
            assert_eq!(output, json!([]));
        } else {
            assert_eq!(output[0]["type"], "tool_search_call");
            assert_eq!(output[0]["status"], status);
            assert_eq!(
                output[0]["arguments"],
                if status == "completed" {
                    json!(["weather"])
                } else {
                    json!({})
                }
            );
        }
    }
}

#[test]
fn prepared_search_state_survives_rounds_and_is_taken_once_for_persistence() {
    let mut request = request_context();
    request.enriched_request.tools = Some(
        serde_json::from_value(json!([
            {"type":"tool_search","execution":"client"},
            {"type":"function","name":"weather","defer_loading":true},
            {"type":"function","name":"hidden","defer_loading":true}
        ]))
        .unwrap(),
    );
    request.enriched_request.parallel_tool_calls = Some(false);
    request.original_request = request.enriched_request.clone();
    let unprepared = AgentPipeline::new(request, None, StreamRelay::detached(), None);
    assert!(
        unprepared
            .ensure_request_prepared()
            .unwrap_err()
            .to_string()
            .contains("require prepared request-scoped state")
    );
    let (mut request, _) = unprepared.into_parts();
    let loaded: Vec<crate::types::tools::ResponsesTool> =
        serde_json::from_value(json!([{"type":"function","name":"weather","defer_loading":true}])).unwrap();
    let mut state = ToolSearchState::build_with_loaded_tools(&request.enriched_request, &loaded, false).unwrap();
    state.prepare_inference_request(&mut request.enriched_request).unwrap();
    let mut agent = AgentPipeline::new(request, Some(state), StreamRelay::detached(), None);
    for _ in 0..2 {
        agent.ensure_request_prepared().unwrap();
        let state = agent.tool_search_state().expect("request keeps prepared search state");
        assert_eq!(state.loaded_public_tools().len(), 1);
        assert!(state.withheld_function_names().contains("hidden"));
        assert!(!state.withheld_function_names().contains("weather"));
        agent
            .run_with_json_body(
                r#"{"id":"upstream","status":"completed","output":[]}"#,
                Validation::Lenient,
                search_context(),
                None,
            )
            .unwrap();
    }
    let metadata = agent
        .take_tool_search_metadata()
        .expect("search metadata survives both rounds");
    assert_eq!(metadata.loaded_tools.len(), 1);
    assert_eq!(
        serde_json::to_value(&metadata.loaded_tools).unwrap()[0]["name"],
        "weather"
    );
    assert_eq!(metadata.effective_tools.unwrap().len(), 3);
    assert!(agent.tool_search_state().is_none());
    assert!(agent.take_tool_search_metadata().is_none());
}

#[tokio::test]
async fn completed_terminal_details_are_preserved_by_both_ingestion_paths() {
    let error = json!({"code": "upstream_error", "message": "Provider supplied terminal details"});
    let lines = [
        json!({"type": "response.created", "response": {"id": "resp_upstream", "status": "in_progress"}}),
        json!({"type": "response.in_progress", "response": {"id": "resp_upstream", "status": "in_progress"}}),
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_upstream",
                "status": "completed",
                "output": [],
                "error": error.clone(),
                "incomplete_details": {"reason": "upstream_error"}
            }
        }),
    ]
    .map(|event| format!("data: {event}"));

    let strict = decode_upstream(request_context(), UpstreamBody::Sse(&lines.join("\n")))
        .await
        .map(|(payload, _)| payload)
        .expect("valid completed stream");
    let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
    let lenient = agent
        .run_with_stream_body(
            futures::stream::iter(lines.map(Ok)),
            Validation::Lenient,
            TranslationContext::default(),
            &ToolRegistry::default(),
            0,
            None,
        )
        .await
        .expect("valid completed stream");

    for (policy, payload) in [("strict", strict), ("lenient", lenient)] {
        assert_eq!(payload.status, "completed", "{policy}");
        assert_eq!(payload.error.as_ref(), Some(&error), "{policy}");
        assert_eq!(
            payload
                .incomplete_details
                .as_ref()
                .and_then(|details| details.reason.as_deref()),
            Some("upstream_error"),
            "{policy}"
        );
    }
}
