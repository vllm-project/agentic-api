//! End-to-end enforcement of `parallel_tool_calls: false` across client-executed tool calls (issue #673).

use std::fmt::Write as _;
use std::sync::Arc;

use agentic_core::executor::{ConversationHandler, ExecuteRequest, ExecutionContext, ExecutorError, ResponseHandler};
use agentic_core::storage::{ConversationStore, ResponseStore};
use agentic_core::test_support::TestContext;
use agentic_core::tool::{ToolError, WebSearchHandler};
use agentic_core::types::io::{OutputItem, ResponsesInput};
use agentic_core::types::request_response::{RequestPayload, ResponsePayload};
use axum::routing::get;
use axum::{Json, Router};
use either::Either;
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::net::TcpListener;

mod support;

fn function_call(id: &str, call_id: &str, name: &str, arguments: &str) -> Value {
    json!({
        "type": "function_call",
        "id": id,
        "call_id": call_id,
        "name": name,
        "arguments": arguments,
        "status": "completed"
    })
}

fn assistant_message(id: &str, text: &str) -> Value {
    json!({
        "type": "message",
        "id": id,
        "role": "assistant",
        "status": "completed",
        "content": [{"type": "output_text", "text": text, "annotations": []}]
    })
}

fn upstream_response(stream: bool, id: &str, items: &[Value]) -> support::MockResponse {
    if !stream {
        return support::MockResponse::Json(
            json!({
                "id": id,
                "object": "response",
                "created_at": 0,
                "model": "test-model",
                "status": "completed",
                "output": items
            })
            .to_string(),
        );
    }
    let mut events = vec![
        json!({"type": "response.created", "response": {"id": id, "status": "in_progress"}}),
        json!({"type": "response.in_progress", "response": {"id": id, "status": "in_progress"}}),
    ];
    for (index, item) in items.iter().enumerate() {
        let mut added = item.clone();
        added["status"] = json!("in_progress");
        if item["type"] == "function_call" {
            added["arguments"] = json!("");
            events.push(json!({
                "type": "response.output_item.added",
                "output_index": index,
                "item": added
            }));
            events.push(json!({
                "type": "response.function_call_arguments.delta",
                "output_index": index,
                "item_id": item["id"],
                "call_id": item["call_id"],
                "delta": item["arguments"]
            }));
            events.push(json!({
                "type": "response.function_call_arguments.done",
                "output_index": index,
                "item_id": item["id"],
                "call_id": item["call_id"],
                "name": item["name"],
                "arguments": item["arguments"]
            }));
            events.push(json!({
                "type": "response.output_item.done",
                "output_index": index,
                "item": item
            }));
        } else {
            added["content"] = json!([]);
            events.push(json!({
                "type": "response.output_item.added",
                "output_index": index,
                "item": added
            }));
            let text = item["content"][0]["text"].as_str().unwrap_or_default();
            events.push(json!({
                "type": "response.output_text.delta",
                "output_index": index,
                "item_id": item["id"],
                "content_index": 0,
                "delta": text
            }));
            events.push(json!({
                "type": "response.output_text.done",
                "output_index": index,
                "item_id": item["id"],
                "content_index": 0,
                "text": text
            }));
            events.push(json!({
                "type": "response.output_item.done",
                "output_index": index,
                "item": item
            }));
        }
    }
    events.push(json!({
        "type": "response.completed",
        "response": {"id": id, "status": "completed", "output": items}
    }));
    let mut body = String::new();
    for event in events {
        writeln!(body, "data: {event}\n").unwrap();
    }
    body.push_str("data: [DONE]\n\n");
    support::MockResponse::Sse(body)
}

async fn run_request(request: RequestPayload, ctx: Arc<ExecutionContext>) -> (ResponsePayload, Vec<Value>) {
    match ExecuteRequest::new(request, ctx).run().await.expect("execute request") {
        Either::Left(response) => (response, Vec::new()),
        Either::Right(stream) => {
            let chunks = stream.collect::<Vec<_>>().await;
            let events = support::streamed_sse_events(&chunks);
            let completed = events
                .iter()
                .find(|event| event["type"] == "response.completed")
                .expect("response.completed")["response"]
                .clone();
            (serde_json::from_value(completed).unwrap(), events)
        }
    }
}

fn make_request(
    stream: bool,
    parallel_tool_calls: Option<bool>,
    input: &Value,
    tools: &Value,
    previous_response_id: Option<String>,
) -> RequestPayload {
    let mut body = json!({
        "model": "test-model",
        "store": true,
        "stream": stream,
        "input": input,
        "tools": tools
    });
    if let Some(flag) = parallel_tool_calls {
        body["parallel_tool_calls"] = json!(flag);
    }
    if let Some(prev) = previous_response_id {
        body["previous_response_id"] = json!(prev);
    }
    serde_json::from_value(body).unwrap()
}

fn contiguous_added_indexes(events: &[Value]) -> Vec<u64> {
    events
        .iter()
        .filter(|event| event["type"] == "response.output_item.added")
        .map(|event| event["output_index"].as_u64().expect("output_index"))
        .collect()
}

struct SingleCallCase {
    label: &'static str,
    tools: Value,
    upstream_items: Vec<Value>,
    kept_call_id: &'static str,
    dropped_call_id: &'static str,
    first_output: Value,
    dropped_output: Value,
}

fn client_tool_search_case() -> SingleCallCase {
    let deferred_weather = json!({
        "type": "function",
        "name": "get_weather",
        "defer_loading": true,
        "parameters": {"type": "object"}
    });
    SingleCallCase {
        label: "client_tool_search",
        tools: json!([
            {"type": "tool_search", "execution": "client"},
            deferred_weather
        ]),
        upstream_items: vec![
            function_call("fc_1", "call_ts_1", "tool_search", r#"{"query":"weather"}"#),
            function_call("fc_2", "call_ts_2", "tool_search", r#"{"query":"time"}"#),
            assistant_message("msg_tail", "searching"),
        ],
        kept_call_id: "call_ts_1",
        dropped_call_id: "call_ts_2",
        first_output: json!({
            "type": "tool_search_output",
            "call_id": "call_ts_1",
            "execution": "client",
            "status": "completed",
            "tools": [deferred_weather]
        }),
        dropped_output: json!({
            "type": "tool_search_output",
            "call_id": "call_ts_2",
            "execution": "client",
            "status": "completed",
            "tools": []
        }),
    }
}

fn single_call_cases() -> Vec<SingleCallCase> {
    vec![
        SingleCallCase {
            label: "function",
            tools: json!([
                {"type": "function", "name": "get_weather", "parameters": {"type": "object"}},
                {"type": "function", "name": "get_time", "parameters": {"type": "object"}}
            ]),
            upstream_items: vec![
                function_call("fc_1", "call_fn_1", "get_weather", r#"{"city":"Paris"}"#),
                function_call("fc_2", "call_fn_2", "get_time", r#"{"city":"Paris"}"#),
                assistant_message("msg_tail", "checking"),
            ],
            kept_call_id: "call_fn_1",
            dropped_call_id: "call_fn_2",
            first_output: json!({"type": "function_call_output", "call_id": "call_fn_1", "output": "21C"}),
            dropped_output: json!({"type": "function_call_output", "call_id": "call_fn_2", "output": "12:00"}),
        },
        SingleCallCase {
            label: "custom",
            tools: json!([
                {"type": "custom", "name": "apply_patch"},
                {"type": "custom", "name": "format_code"}
            ]),
            upstream_items: vec![
                function_call("fc_1", "call_custom_1", "apply_patch", r#"{"input":"patch-1"}"#),
                function_call("fc_2", "call_custom_2", "format_code", r#"{"input":"fmt-2"}"#),
                assistant_message("msg_tail", "patching"),
            ],
            kept_call_id: "call_custom_1",
            dropped_call_id: "call_custom_2",
            first_output: json!({"type": "custom_tool_call_output", "call_id": "call_custom_1", "output": "applied"}),
            dropped_output: json!({"type": "custom_tool_call_output", "call_id": "call_custom_2", "output": "formatted"}),
        },
        SingleCallCase {
            label: "shell",
            tools: json!([{"type": "shell", "environment": {"type": "local"}}]),
            upstream_items: vec![
                function_call("fc_1", "call_shell_1", "shell", r#"{"commands":["pwd"]}"#),
                function_call("fc_2", "call_shell_2", "shell", r#"{"commands":["ls"]}"#),
                assistant_message("msg_tail", "running"),
            ],
            kept_call_id: "call_shell_1",
            dropped_call_id: "call_shell_2",
            first_output: json!({
                "type": "shell_call_output",
                "call_id": "call_shell_1",
                "output": [{"stdout": "/workspace", "stderr": "", "outcome": {"type": "exit", "exit_code": 0}}]
            }),
            dropped_output: json!({
                "type": "shell_call_output",
                "call_id": "call_shell_2",
                "output": [{"stdout": "README.md", "stderr": "", "outcome": {"type": "exit", "exit_code": 0}}]
            }),
        },
        SingleCallCase {
            label: "namespace",
            tools: json!([{
                "type": "namespace",
                "name": "travel",
                "tools": [
                    {"type": "function", "name": "get_weather", "parameters": {"type": "object"}},
                    {"type": "function", "name": "get_timezone", "parameters": {"type": "object"}}
                ]
            }]),
            upstream_items: vec![
                function_call(
                    "fc_1",
                    "call_ns_1",
                    "agentic_ns__travel__get_weather",
                    r#"{"city":"Paris"}"#,
                ),
                function_call(
                    "fc_2",
                    "call_ns_2",
                    "agentic_ns__travel__get_timezone",
                    r#"{"city":"Paris"}"#,
                ),
                assistant_message("msg_tail", "looking up"),
            ],
            kept_call_id: "call_ns_1",
            dropped_call_id: "call_ns_2",
            first_output: json!({"type": "function_call_output", "call_id": "call_ns_1", "output": "clear"}),
            dropped_output: json!({"type": "function_call_output", "call_id": "call_ns_2", "output": "CET"}),
        },
        client_tool_search_case(),
    ]
}

#[tokio::test]
async fn single_client_call_enforced_across_tool_kinds_and_transports() {
    for case in &single_call_cases() {
        for stream in [false, true] {
            for parallel_tool_calls in [None, Some(false)] {
                assert_single_client_call_case(case, stream, parallel_tool_calls).await;
            }
        }
    }
}

async fn assert_single_client_call_case(case: &SingleCallCase, stream: bool, parallel_tool_calls: Option<bool>) {
    let fixture = support::TestFixture::new_with_responses(vec![
        upstream_response(stream, "resp_turn_1", &case.upstream_items),
        upstream_response(stream, "resp_turn_2", &[assistant_message("msg_done", "all done")]),
    ])
    .await;

    let (first, events) = run_request(
        make_request(stream, parallel_tool_calls, &json!("run tools"), &case.tools, None),
        Arc::clone(&fixture.exec_ctx),
    )
    .await;

    assert_eq!(first.output.len(), 2, "{}: stream={stream}", case.label);
    let first_json = serde_json::to_value(&first.output).unwrap();
    assert_eq!(first_json[0]["call_id"], case.kept_call_id, "{}", case.label);
    assert_eq!(first_json[1]["type"], "message", "{}", case.label);
    assert!(
        !first_json.to_string().contains(case.dropped_call_id),
        "{}: dropped call leaked into response.output",
        case.label
    );

    let stored = fixture
        .exec_ctx
        .resp_handler
        .get_snapshot(&first.id)
        .await
        .expect("stored snapshot");
    let stored_json = serde_json::to_value(&stored.output).unwrap();
    assert!(
        !stored_json.to_string().contains(case.dropped_call_id),
        "{}: dropped call leaked into stored response",
        case.label
    );

    if stream {
        assert!(
            !events
                .iter()
                .any(|event| event.to_string().contains(case.dropped_call_id)),
            "{}: dropped call leaked into SSE frames",
            case.label
        );
        assert_eq!(
            contiguous_added_indexes(&events),
            vec![0, 1],
            "{}: streamed output_index must stay contiguous",
            case.label
        );
    }

    // Submitting an output for the dropped second call must be rejected as unknown.
    let err = ExecuteRequest::new(
        make_request(
            stream,
            parallel_tool_calls,
            &json!([case.first_output.clone(), case.dropped_output.clone()]),
            &case.tools,
            Some(first.id.clone()),
        ),
        Arc::clone(&fixture.exec_ctx),
    )
    .run()
    .await
    .err()
    .expect("output for dropped call must fail");
    assert!(
        matches!(&err, ExecutorError::Tool(ToolError::UnknownCallOutput { call_id }) if call_id == case.dropped_call_id),
        "{}: unexpected error {err}",
        case.label
    );

    // Answering ONLY the kept first call succeeds cleanly.
    let (second, _) = run_request(
        make_request(
            stream,
            parallel_tool_calls,
            &json!([case.first_output.clone()]),
            &case.tools,
            Some(first.id.clone()),
        ),
        Arc::clone(&fixture.exec_ctx),
    )
    .await;
    assert_eq!(second.status, "completed");
    assert_eq!(support::output_text(&second), "all done");
}

#[tokio::test]
async fn parallel_tool_calls_true_preserves_multiple_client_calls() {
    let tools = json!([
        {"type": "function", "name": "get_weather", "parameters": {"type": "object"}},
        {"type": "function", "name": "get_time", "parameters": {"type": "object"}}
    ]);
    let items = vec![
        function_call("fc_1", "call_1", "get_weather", r#"{"city":"Paris"}"#),
        function_call("fc_2", "call_2", "get_time", r#"{"city":"Paris"}"#),
        assistant_message("msg_tail", "both"),
    ];

    for stream in [false, true] {
        let fixture =
            support::TestFixture::new_with_responses(vec![upstream_response(stream, "resp_par", &items)]).await;
        let (response, events) = run_request(
            make_request(stream, Some(true), &json!("both"), &tools, None),
            Arc::clone(&fixture.exec_ctx),
        )
        .await;

        assert_eq!(response.output.len(), 3, "stream={stream}");
        if stream {
            assert_eq!(contiguous_added_indexes(&events), vec![0, 1, 2]);
        }
    }
}

async fn spawn_mock_web_search() -> String {
    let app = Router::new().route(
        "/v1/search",
        get(|| async {
            Json(json!({
                "results": {
                    "web": [{"url": "https://example.com", "title": "Search", "description": "Result"}]
                }
            }))
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[tokio::test]
async fn single_client_call_preserves_gateway_calls_and_contiguous_streaming_indexes() {
    let search_url = spawn_mock_web_search().await;
    let tools = json!([
        {"type": "web_search"},
        {"type": "function", "name": "get_weather", "parameters": {"type": "object"}},
        {"type": "function", "name": "get_time", "parameters": {"type": "object"}}
    ]);

    let orders = [
        (
            "client_before_gateway",
            vec![
                function_call("fc_1", "call_keep", "get_weather", r#"{"city":"Paris"}"#),
                function_call("fc_2", "call_drop", "get_time", r#"{"city":"Paris"}"#),
                function_call("fc_ws", "call_ws", "web_search", r#"{"queries":["paris"]}"#),
                assistant_message("msg_tail", "done"),
            ],
            vec!["function_call", "web_search_call", "message"],
        ),
        (
            "gateway_before_client",
            vec![
                function_call("fc_ws", "call_ws", "web_search", r#"{"queries":["paris"]}"#),
                function_call("fc_1", "call_keep", "get_weather", r#"{"city":"Paris"}"#),
                function_call("fc_2", "call_drop", "get_time", r#"{"city":"Paris"}"#),
                assistant_message("msg_tail", "done"),
            ],
            vec!["web_search_call", "function_call", "message"],
        ),
    ];

    for (label, items, expected_types) in &orders {
        for stream in [false, true] {
            let llm = support::MockServer::start_deque(vec![
                upstream_response(stream, "resp_mix_1", items),
                upstream_response(stream, "resp_mix_2", &[assistant_message("msg_final", "finished")]),
            ])
            .await;
            let pool = support::setup_pool().await;
            let client = Arc::new(reqwest::Client::new());
            let exec_ctx = Arc::new(
                TestContext::new(llm.url().to_owned())
                    .handlers(
                        ConversationHandler::new(ConversationStore::new(Arc::clone(&pool))),
                        ResponseHandler::new(ResponseStore::new(pool)),
                    )
                    .client(Arc::clone(&client))
                    .gateway_executor(Arc::new(WebSearchHandler::with_api_key(
                        client,
                        "test-key".to_owned(),
                        &search_url,
                    )))
                    .build()
                    .await,
            );

            let (first, events) = run_request(
                make_request(stream, Some(false), &json!("mixed"), &tools, None),
                Arc::clone(&exec_ctx),
            )
            .await;

            let actual_types: Vec<String> = first
                .output
                .iter()
                .map(|item| serde_json::to_value(item).unwrap()["type"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(actual_types, *expected_types, "{label} stream={stream}");
            assert!(
                !serde_json::to_string(&first.output).unwrap().contains("call_drop"),
                "{label}: dropped client call must not appear in output"
            );
            assert!(
                first
                    .output
                    .iter()
                    .any(|item| matches!(item, OutputItem::FunctionCall(call) if call.call_id == "call_keep")),
                "{label}: kept client call must remain"
            );

            if stream {
                assert!(
                    !events.iter().any(|event| event.to_string().contains("call_drop")),
                    "{label}: dropped call leaked into SSE stream"
                );
                assert_eq!(
                    contiguous_added_indexes(&events),
                    vec![0, 1, 2],
                    "{label}: mixed gateway + client stream indexes must stay contiguous"
                );
            }

            // Answering ONLY the kept client call completes the conversation cleanly.
            let mut next = make_request(
                stream,
                Some(false),
                &json!([{"type": "function_call_output", "call_id": "call_keep", "output": "21C"}]),
                &tools,
                Some(first.id.clone()),
            );
            next.input = ResponsesInput::from(next.input.into_canonical_items());
            let (second, _) = run_request(next, Arc::clone(&exec_ctx)).await;
            assert_eq!(support::output_text(&second), "finished", "{label} stream={stream}");
        }
    }
}

fn sse_body(events: &[Value]) -> support::MockResponse {
    let mut body = String::new();
    for event in events {
        writeln!(body, "data: {event}\n").unwrap();
    }
    body.push_str("data: [DONE]\n\n");
    support::MockResponse::Sse(body)
}

fn interleaved_out_of_order_events() -> Vec<Value> {
    let call_0 = function_call("fc_0", "call_fn_0", "get_weather", r#"{"city":"Paris"}"#);
    let call_1 = function_call("fc_1", "call_fn_1", "get_time", r#"{"city":"Tokyo"}"#);
    let msg_2 = assistant_message("msg_tail", "checking");

    // Named client call at output_index 1 arrives and streams deltas before output_index 0 arrives,
    // and finishes before output_index 0 finishes; a trailing message sits at output_index 2.
    vec![
        json!({"type": "response.created", "response": {"id": "resp_interleaved", "status": "in_progress"}}),
        json!({"type": "response.in_progress", "response": {"id": "resp_interleaved", "status": "in_progress"}}),
        json!({
            "type": "response.output_item.added",
            "output_index": 1,
            "item": {"id": "fc_1", "type": "function_call", "call_id": "call_fn_1", "name": "get_time", "arguments": "", "status": "in_progress"}
        }),
        json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 1,
            "item_id": "fc_1",
            "call_id": "call_fn_1",
            "delta": "{\"city\":\"Tokyo\""
        }),
        json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {"id": "fc_0", "type": "function_call", "call_id": "call_fn_0", "name": "get_weather", "arguments": "", "status": "in_progress"}
        }),
        json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 0,
            "item_id": "fc_0",
            "call_id": "call_fn_0",
            "delta": "{\"city\":\"Paris\"}"
        }),
        json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 1,
            "item_id": "fc_1",
            "call_id": "call_fn_1",
            "delta": "}"
        }),
        json!({
            "type": "response.function_call_arguments.done",
            "output_index": 1,
            "item_id": "fc_1",
            "call_id": "call_fn_1",
            "name": "get_time",
            "arguments": "{\"city\":\"Tokyo\"}"
        }),
        json!({"type": "response.output_item.done", "output_index": 1, "item": call_1}),
        json!({
            "type": "response.output_item.added",
            "output_index": 2,
            "item": {"id": "msg_tail", "type": "message", "role": "assistant", "status": "in_progress", "content": []}
        }),
        json!({
            "type": "response.output_text.delta",
            "output_index": 2,
            "item_id": "msg_tail",
            "content_index": 0,
            "delta": "checking"
        }),
        json!({
            "type": "response.function_call_arguments.done",
            "output_index": 0,
            "item_id": "fc_0",
            "call_id": "call_fn_0",
            "name": "get_weather",
            "arguments": "{\"city\":\"Paris\"}"
        }),
        json!({"type": "response.output_item.done", "output_index": 0, "item": call_0}),
        json!({
            "type": "response.output_text.done",
            "output_index": 2,
            "item_id": "msg_tail",
            "content_index": 0,
            "text": "checking"
        }),
        json!({"type": "response.output_item.done", "output_index": 2, "item": msg_2}),
        json!({
            "type": "response.completed",
            "response": {"id": "resp_interleaved", "status": "completed", "output": [call_0, call_1, msg_2]}
        }),
    ]
}

fn assert_interleaved_stream_events(events: &[Value], parallel_tool_calls: Option<bool>) {
    assert!(
        !events.iter().any(|event| event.to_string().contains("call_fn_1")),
        "dropped index-1 call leaked into SSE frames (parallel_tool_calls={parallel_tool_calls:?})"
    );
    let item_events = |event_type: &str| -> Vec<(u64, String, Option<String>)> {
        events
            .iter()
            .filter(|event| event["type"] == event_type)
            .map(|event| {
                (
                    event["output_index"].as_u64().expect("output_index"),
                    event["item"]["type"].as_str().unwrap().to_owned(),
                    event["item"].get("call_id").and_then(Value::as_str).map(str::to_owned),
                )
            })
            .collect()
    };
    let expected_lifecycle = vec![
        (0, "function_call".to_owned(), Some("call_fn_0".to_owned())),
        (1, "message".to_owned(), None),
    ];
    assert_eq!(item_events("response.output_item.added"), expected_lifecycle);
    assert_eq!(item_events("response.output_item.done"), expected_lifecycle);
    assert!(
        events
            .iter()
            .filter(|event| {
                matches!(
                    event["type"].as_str(),
                    Some("response.function_call_arguments.delta" | "response.function_call_arguments.done")
                )
            })
            .all(|event| event["output_index"] == 0),
        "all streamed argument events must belong to output_index 0"
    );
    assert!(
        events
            .iter()
            .filter(|event| {
                matches!(
                    event["type"].as_str(),
                    Some("response.output_text.delta" | "response.output_text.done")
                )
            })
            .all(|event| event["output_index"] == 1),
        "all streamed text events must shift cleanly to output_index 1"
    );
}

#[tokio::test]
async fn single_client_call_interleaved_out_of_order_indexes_agree_across_stream_terminal_store_and_continuation() {
    let tools = json!([
        {"type": "function", "name": "get_weather", "parameters": {"type": "object"}},
        {"type": "function", "name": "get_time", "parameters": {"type": "object"}}
    ]);
    let interleaved_events = interleaved_out_of_order_events();

    for parallel_tool_calls in [None, Some(false)] {
        let fixture = support::TestFixture::new_with_responses(vec![
            sse_body(&interleaved_events),
            upstream_response(true, "resp_turn_2", &[assistant_message("msg_done", "all done")]),
        ])
        .await;

        let (first, events) = run_request(
            make_request(true, parallel_tool_calls, &json!("run tools"), &tools, None),
            Arc::clone(&fixture.exec_ctx),
        )
        .await;

        // 1. Streamed frames only carry call_fn_0 (output_index 0) and msg_tail (output_index 1).
        assert_interleaved_stream_events(&events, parallel_tool_calls);

        // 2. Terminal response.completed agrees with the stream.
        assert_eq!(first.output.len(), 2);
        let first_json = serde_json::to_value(&first.output).unwrap();
        assert_eq!(first_json[0]["call_id"], "call_fn_0");
        assert_eq!(first_json[1]["type"], "message");
        assert!(!first_json.to_string().contains("call_fn_1"));

        // 3. Persisted snapshot agrees with the stream and terminal payload.
        let stored = fixture
            .exec_ctx
            .resp_handler
            .get_snapshot(&first.id)
            .await
            .expect("stored snapshot");
        assert_eq!(serde_json::to_value(&stored.output).unwrap(), first_json);

        // 4. Continuation rejects the dropped index-1 call and succeeds with the kept index-0 call.
        let err = ExecuteRequest::new(
            make_request(
                true,
                parallel_tool_calls,
                &json!([{"type": "function_call_output", "call_id": "call_fn_1", "output": "12:00"}]),
                &tools,
                Some(first.id.clone()),
            ),
            Arc::clone(&fixture.exec_ctx),
        )
        .run()
        .await
        .err()
        .expect("output for dropped call_fn_1 must fail");
        assert!(
            matches!(&err, ExecutorError::Tool(ToolError::UnknownCallOutput { call_id }) if call_id == "call_fn_1"),
            "unexpected error: {err}"
        );

        let (second, _) = run_request(
            make_request(
                true,
                parallel_tool_calls,
                &json!([{"type": "function_call_output", "call_id": "call_fn_0", "output": "21C"}]),
                &tools,
                Some(first.id.clone()),
            ),
            Arc::clone(&fixture.exec_ctx),
        )
        .await;
        assert_eq!(second.status, "completed");
        assert_eq!(support::output_text(&second), "all done");
    }
}
