//! The client-executed `computer` tool through the executor: restoration, streaming, continuation and rejections.
use std::fmt::Write;
use std::sync::Arc;

use agentic_core::executor::request::RequestContext;
use agentic_core::executor::{ExecuteRequest, ExecutorError, UpstreamBody, decode_upstream};
use agentic_core::storage::ResponseStore;
use agentic_core::tool::model_visible_namespace_member_name;
use agentic_core::types::conversations::ConversationMetadata;
use agentic_core::types::io::{ComputerCallStatus, InOutItem, InputItem, OutputItem, ResponsesInput};
use agentic_core::types::request_response::{RequestPayload, ResponsePayload};
use either::Either;
use futures::StreamExt;
use serde_json::{Value, json};

mod support;

const SCREENSHOT: &str = "data:image/png;base64,iVBORw0KGgo=";

fn request(stream: bool) -> RequestPayload {
    serde_json::from_value(json!({
        "model": "test-model", "input": "Open the filters", "store": true, "stream": stream,
        "tools": [{"type": "computer"}]
    }))
    .unwrap()
}

fn actions() -> Value {
    json!([{"type": "click", "button": "left", "keys": null, "x": 123, "y": 122}, {"type": "type", "text": "penguin"}])
}

fn screenshot_output() -> Value {
    json!({"type": "computer_call_output", "call_id": "call_1",
        "output": {"type": "computer_screenshot", "image_url": SCREENSHOT, "detail": "original"}})
}

fn context() -> RequestContext {
    let request = request(true);
    RequestContext {
        multi_agent_tree: None,
        original_request: request.clone(),
        enriched_request: request,
        new_input_items: Vec::new(),
        response_id: "resp_reserved".to_owned(),
        tenant_id: agentic_core::types::tenant::DEFAULT_TENANT_ID.to_owned(),
        conversation_id: None,
        checkpoint: None,
        continuation: None,
        approved_mcp_calls: None,
    }
}

fn sse(events: &[Value]) -> String {
    let mut stream = String::new();
    for event in events {
        write!(&mut stream, "data: {event}\n\n").unwrap();
    }
    stream.push_str("data: [DONE]\n\n");
    stream
}

/// The model's call, streamed with argument deltas as a function-calling upstream sends it.
fn function_call_stream(arguments: &str) -> String {
    function_call_stream_ending(arguments, "completed")
}

/// [`function_call_stream`] whose `response.completed` carries `status`, as vLLM ends a cut-off stream.
fn function_call_stream_ending(arguments: &str, status: &str) -> String {
    let (head, tail) = arguments.split_at(arguments.len() / 2);
    let added = json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "computer",
        "arguments": "", "status": "in_progress"});
    let done = json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "computer",
        "arguments": arguments, "status": "completed"});
    sse(&[
        json!({"type": "response.created", "response": {"id": "resp_upstream", "status": "in_progress"}}),
        json!({"type": "response.in_progress", "response": {"id": "resp_upstream", "status": "in_progress"}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": added}),
        json!({"type": "response.function_call_arguments.delta", "output_index": 0, "item_id": "fc_1", "delta": head}),
        json!({"type": "response.function_call_arguments.delta", "output_index": 0, "item_id": "fc_1", "delta": tail}),
        json!({"type": "response.function_call_arguments.done", "output_index": 0, "item_id": "fc_1",
            "arguments": arguments}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": done}),
        json!({"type": "response.completed", "response": {"id": "resp_upstream", "status": status,
            "output": [done]}}),
    ])
}

fn model_response(stream: bool, computer: bool) -> support::MockResponse {
    let arguments = json!({"actions": actions()}).to_string();
    let message = json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": "1 animal", "annotations": []}]});
    match (stream, computer) {
        (true, true) => support::MockResponse::Sse(function_call_stream(&arguments)),
        (true, false) => support::MockResponse::Sse(sse(&[
            json!({"type": "response.created", "response": {"id": "resp_upstream", "status": "in_progress"}}),
            json!({"type": "response.in_progress", "response": {"id": "resp_upstream", "status": "in_progress"}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                "item": {"type": "message", "id": "msg_1", "role": "assistant", "status": "in_progress", "content": []}}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": message}),
            json!({"type": "response.completed", "response": {"id": "resp_upstream", "status": "completed",
                "output": [message]}}),
        ])),
        (false, computer) => {
            let item = if computer {
                json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "computer",
                    "arguments": arguments, "status": "completed"})
            } else {
                message
            };
            support::MockResponse::Json(
                json!({"id": "resp_upstream", "object": "response", "model": "test-model", "status": "completed",
                    "output": [item]})
                .to_string(),
            )
        }
    }
}

/// Runs a request; for a stream, also returns its public events after checking a strict replay of them.
async fn run(
    request: RequestPayload,
    ctx: Arc<agentic_core::executor::ExecutionContext>,
) -> (ResponsePayload, Vec<Value>) {
    match ExecuteRequest::new(request, ctx).run().await.unwrap() {
        Either::Left(response) => (response, Vec::new()),
        Either::Right(stream) => {
            let chunks = stream.collect::<Vec<_>>().await;
            let events = support::streamed_sse_events(&chunks);
            let response = events
                .iter()
                .find(|event| event["type"] == "response.completed")
                .expect("completed response");
            decode_upstream(context(), UpstreamBody::Sse(&chunks.join("")))
                .await
                .expect("public strict replay");
            (serde_json::from_value(response["response"].clone()).unwrap(), events)
        }
    }
}

async fn rejection(request: RequestPayload, ctx: Arc<agentic_core::executor::ExecutionContext>) -> ExecutorError {
    match ExecuteRequest::new(request, ctx).run().await {
        Err(error) => error,
        Ok(_) => panic!("the request must be rejected"),
    }
}

/// The recorded provider lifecycle: added without actions, done with them, and no argument deltas.
fn assert_recorded_lifecycle(events: &[Value]) {
    let item_events: Vec<_> = events
        .iter()
        .filter(|event| {
            event["type"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("response.output_item"))
        })
        .collect();
    assert_eq!(item_events.len(), 2, "{events:?}");
    assert_eq!(
        item_events[0]["item"],
        json!({"type": "computer_call", "id": "cu_1", "call_id": "call_1", "status": "in_progress"})
    );
    assert_eq!(item_events[1]["item"]["actions"], actions());
    assert!(
        !events.iter().any(|event| event["type"]
            .as_str()
            .is_some_and(|kind| kind.starts_with("response.function_call"))),
        "{events:?}"
    );
}

#[tokio::test]
async fn client_computer_loop_blocking_and_streaming() {
    for stream in [false, true] {
        let fixture = support::TestFixture::new_with_responses(vec![
            model_response(stream, true),
            model_response(stream, false),
            model_response(stream, false),
        ])
        .await;
        let (first, events) = run(request(stream), fixture.exec_ctx.clone()).await;
        assert_eq!(
            serde_json::to_value(&first.tools).unwrap(),
            json!([{"type": "computer"}])
        );
        let OutputItem::ComputerCall(call) = &first.output[0] else {
            panic!("a public computer_call, not {:?}", first.output[0])
        };
        assert_eq!(call.status, Some(ComputerCallStatus::Completed));
        assert_eq!(
            serde_json::to_value(&first.output[0]).unwrap(),
            json!({"type": "computer_call", "id": "cu_1", "call_id": "call_1", "status": "completed",
                "actions": actions()}),
            "restored once, with no synthesized pending_safety_checks"
        );
        assert_eq!(
            fixture.request_bodies().await.len(),
            1,
            "a computer call waits for the client"
        );
        if stream {
            assert_recorded_lifecycle(&events);
        }

        let mut continuation = request(stream);
        continuation.tools = None;
        continuation.previous_response_id = Some(first.id);
        continuation.input = serde_json::from_value(json!([screenshot_output()])).unwrap();
        let (answer, _) = run(continuation, fixture.exec_ctx.clone()).await;
        assert_eq!(support::output_text(&answer), "1 animal");
        let requests = fixture.request_bodies().await;
        let history = requests[1]["input"].as_array().unwrap();
        let call = history
            .iter()
            .find(|item| item["type"] == "function_call")
            .expect("lowered call");
        assert_eq!(call["name"], "computer");
        assert_eq!(
            serde_json::from_str::<Value>(call["arguments"].as_str().unwrap()).unwrap(),
            json!({"actions": actions()})
        );
        let output = history
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .expect("lowered output");
        assert_eq!(
            output["output"],
            json!([{"type": "input_image", "image_url": SCREENSHOT, "detail": "original"}]),
            "the model sees the screenshot as the call's output"
        );
        assert!(
            !history
                .iter()
                .any(|item| item["type"].as_str().is_some_and(|kind| kind.starts_with("computer")))
        );
        let (_, stored) = ResponseStore::new(Arc::clone(&fixture.pool))
            .rehydrate(agentic_core::types::tenant::DEFAULT_TENANT_ID, &answer.id)
            .await
            .unwrap();
        assert!(
            stored
                .iter()
                .any(|item| matches!(item, InOutItem::Input(InputItem::ComputerCallOutput(_))))
        );

        // A later turn lowers the persisted call and screenshot again.
        let mut third = request(stream);
        third.previous_response_id = Some(answer.id);
        third.input = ResponsesInput::Text("How many animals?".to_owned());
        run(third, fixture.exec_ctx.clone()).await;
        let requests = fixture.request_bodies().await;
        assert!(
            requests[2]["input"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["output"][0]["image_url"] == SCREENSHOT)
        );
    }
}

#[tokio::test]
async fn forced_computer_choice_reaches_upstream_as_the_computer_function() {
    let fixture = support::TestFixture::new_with_responses(vec![model_response(false, true)]).await;
    let mut forced = request(false);
    forced.tool_choice = Some(serde_json::from_value(json!({"type": "computer"})).unwrap());
    let (response, _) = run(forced, fixture.exec_ctx.clone()).await;
    assert_eq!(
        serde_json::to_value(&response.tool_choice).unwrap(),
        json!({"type": "computer"})
    );
    let requests = fixture.request_bodies().await;
    assert_eq!(
        requests[0]["tool_choice"],
        json!({"type": "function", "name": "computer"})
    );
    assert_eq!(requests[0]["tools"][0]["name"], "computer");
}

#[tokio::test]
async fn malformed_model_actions_fail_instead_of_leaking_a_function_call() {
    let fixture = support::TestFixture::new_with_responses(vec![support::MockResponse::Json(
        json!({"id": "resp_upstream", "object": "response", "model": "test-model", "status": "completed",
            "output": [{"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "computer",
                "arguments": "{\"actions\":[{\"type\":\"zoom\"}]}", "status": "completed"}]})
        .to_string(),
    )])
    .await;
    let error = rejection(request(false), fixture.exec_ctx.clone()).await;
    assert!(
        error
            .error_message()
            .contains("computer function call contains invalid action arguments"),
        "{error}"
    );
}

#[tokio::test]
async fn recorded_rejections_match_the_reference_envelopes() {
    let fixture = support::TestFixture::new_with_responses(Vec::new()).await;
    let user = json!({"type": "message", "role": "user", "content": "Open the filters"});
    for (items, param, code, message) in [
        (
            json!([user, {"type": "computer_call", "call_id": "call_1", "action": {"type": "screenshot"}}]),
            Some("input"),
            None,
            "Computer call input must include exactly one of `action` or `actions`.",
        ),
        (
            json!([user, {"type": "computer_call", "call_id": "call_1", "status": "incomplete"}]),
            Some("input"),
            None,
            "Computer call input must include exactly one of `action` or `actions`.",
        ),
        (
            json!([user, {"type": "computer_call", "call_id": "call_1", "actions": [{"type": "screenshot"}]},
                {"type": "computer_call_output", "call_id": "call_1", "output": {"type": "computer_screenshot"}}]),
            Some("input[2].output"),
            Some("missing_mutually_exclusive_parameters"),
            "Missing mutually exclusive parameters: 'input[2].output'. Ensure you are providing exactly one of: \
             'file_id' or 'image_url'.",
        ),
    ] {
        let mut replay = request(false);
        replay.store = false;
        replay.input = serde_json::from_value(items.clone()).unwrap();
        let error = rejection(replay, fixture.exec_ctx.clone()).await;
        assert_eq!(error.http_status(), http::StatusCode::BAD_REQUEST, "{items}");
        let body: Value = serde_json::from_slice(&error.into_response_body()).unwrap();
        assert_eq!(
            body["error"],
            json!({"message": message, "type": "invalid_request_error", "param": param, "code": code}),
            "{items}"
        );
    }
    assert!(fixture.request_bodies().await.is_empty(), "rejected before inference");
}

#[tokio::test]
async fn multi_agent_requests_reject_computer_use() {
    let fixture = support::TestFixture::new_with_responses(Vec::new()).await;
    for (tools, input) in [
        (json!([{"type": "computer"}]), json!("Open the filters")),
        (
            json!([]),
            json!([{"type": "computer_call", "call_id": "call_1", "actions": [{"type": "screenshot"}]},
            screenshot_output()]),
        ),
    ] {
        let multi_agent: RequestPayload = serde_json::from_value(json!({
            "model": "test-model", "store": true, "tools": tools, "input": input,
            "multi_agent": {"enabled": true}
        }))
        .unwrap();
        let error = rejection(multi_agent, fixture.exec_ctx.clone()).await;
        assert!(
            error
                .error_message()
                .contains("the computer tool is not supported with multi_agent"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn recorded_reference_computer_streams_replay_strictly() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/cassettes/computer");
    let path = root.join("computer-openai-reference-loop-gpt-6.2-sol-streaming.yaml");
    let cassette = support::load_cassette(path.to_str().unwrap());
    let mut calls = 0;
    for (index, turn) in cassette.turns.iter().enumerate() {
        let Some(sse) = turn.response.sse.as_ref() else {
            continue;
        };
        let (response, _) = decode_upstream(context(), UpstreamBody::Sse(&sse.join("")))
            .await
            .unwrap_or_else(|error| panic!("turn {index}: {error}"));
        for item in &response.output {
            if let OutputItem::ComputerCall(call) = item {
                assert_eq!(call.status, Some(ComputerCallStatus::Completed));
                assert!(call.actions.as_ref().is_some_and(|actions| !actions.is_empty()));
                assert!(call.pending_safety_checks.is_none());
                calls += 1;
            }
        }
    }
    assert!(calls >= 2, "the recorded loop has a screenshot call and an action call");
}

#[tokio::test]
async fn allowed_tools_computer_entry_reaches_upstream_as_the_computer_function() {
    let fixture = support::TestFixture::new_with_responses(vec![model_response(false, true)]).await;
    let mut selected = request(false);
    selected.tool_choice = Some(
        serde_json::from_value(json!({"type": "allowed_tools", "mode": "required", "tools": [{"type": "computer"}]}))
            .unwrap(),
    );
    let (response, _) = run(selected, fixture.exec_ctx.clone()).await;
    assert!(matches!(response.output[0], OutputItem::ComputerCall(_)));
    let requests = fixture.request_bodies().await;
    assert_eq!(
        requests[0]["tool_choice"],
        json!({"type": "allowed_tools", "mode": "required", "tools": [{"type": "function", "name": "computer"}]})
    );
}

#[tokio::test]
async fn streamed_malformed_model_actions_end_in_an_error_without_a_function_call() {
    let fixture = support::TestFixture::new_with_responses(vec![support::MockResponse::Sse(function_call_stream(
        r#"{"actions":[{"type":"zoom"}]}"#,
    ))])
    .await;
    let Either::Right(stream) = ExecuteRequest::new(request(true), fixture.exec_ctx.clone())
        .run()
        .await
        .unwrap()
    else {
        panic!("a streamed response");
    };
    let events = support::streamed_sse_events(&stream.collect::<Vec<_>>().await);
    assert!(events.iter().any(|event| event["type"] == "error"), "{events:?}");
    assert!(
        !events.iter().any(|event| event["item"]["type"] == "function_call"
            || event["type"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("response.function_call"))),
        "{events:?}"
    );
}

#[tokio::test]
async fn computer_choice_and_screenshots_need_a_declared_computer_tool() {
    let fixture = support::TestFixture::new_with_responses(Vec::new()).await;
    let mut undeclared = request(false);
    undeclared.tools = Some(Vec::new());
    undeclared.tool_choice = Some(serde_json::from_value(json!({"type": "computer"})).unwrap());
    let error = rejection(undeclared, fixture.exec_ctx.clone()).await;
    assert_eq!(error.http_status(), http::StatusCode::BAD_REQUEST);
    assert!(
        error
            .error_message()
            .contains("computer tool_choice requires a declared computer tool"),
        "{error}"
    );

    // The recorded envelope (errors leg, turn 5): a screenshot submitted while no computer tool is declared.
    let mut submitted = request(false);
    submitted.store = false;
    submitted.tools = Some(Vec::new());
    submitted.input = serde_json::from_value(json!([
        {"type": "message", "role": "user", "content": "Open the filters"},
        {"type": "computer_call", "call_id": "call_1", "actions": [{"type": "screenshot"}]},
        screenshot_output()
    ]))
    .unwrap();
    let error = rejection(submitted, fixture.exec_ctx.clone()).await;
    let body: Value = serde_json::from_slice(&error.into_response_body()).unwrap();
    assert_eq!(
        body["error"],
        json!({"message": "You provided computer_output, but the \"computer\" tool is not enabled.",
            "type": "invalid_request_error", "param": "input", "code": null})
    );
    assert!(fixture.request_bodies().await.is_empty(), "rejected before inference");
}

#[tokio::test]
async fn a_namespaced_function_sharing_a_client_tools_name_stays_a_function_call() {
    for (builtin, name, own_arguments) in [
        (
            json!({"type": "computer"}),
            "computer",
            json!({"actions": [{"type": "screenshot"}]}),
        ),
        (
            json!({"type": "shell", "environment": {"type": "local"}}),
            "shell",
            json!({"commands": ["pwd"]}),
        ),
        (
            json!({"type": "custom", "name": "patch"}),
            "patch",
            json!({"input": "x"}),
        ),
    ] {
        let tools = json!([builtin, {"type": "namespace", "name": "inventory", "description": "Asset records.",
            "tools": [{"type": "function", "name": name, "parameters": {"type": "object", "properties": {}}}]}]);
        // Arguments the built-in tool would refuse, and arguments it would take as its own.
        for arguments in [json!({"asset_id": "x"}).to_string(), own_arguments.to_string()] {
            for stream in [false, true] {
                let model_name = model_visible_namespace_member_name("inventory", name);
                let response = if stream {
                    support::MockResponse::Sse(
                        function_call_stream(&arguments)
                            .replace(r#""name":"computer""#, &format!(r#""name":"{model_name}""#)),
                    )
                } else {
                    let call = json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": model_name,
                        "arguments": arguments, "status": "completed"});
                    support::MockResponse::Json(
                        json!({"id": "resp_upstream", "object": "response", "model": "test-model",
                            "status": "completed", "output": [call]})
                        .to_string(),
                    )
                };
                let fixture = support::TestFixture::new_with_responses(vec![response]).await;
                let mut request = request(stream);
                request.tools = serde_json::from_value(tools.clone()).unwrap();
                let (response, events) = run(request, fixture.exec_ctx.clone()).await;
                let expected = json!({"type": "function_call", "id": "fc_1", "call_id": "call_1",
                    "namespace": "inventory", "name": name, "arguments": arguments, "status": "completed"});
                assert_eq!(
                    serde_json::to_value(&response.output).unwrap(),
                    json!([expected]),
                    "stream={stream}"
                );
                if stream {
                    let done = events
                        .iter()
                        .find(|event| event["type"] == "response.output_item.done")
                        .expect("the call's done event");
                    assert_eq!(done["item"], expected, "the stream and the final response agree");
                }
            }
        }
    }
}

fn first_call_id(response: &ResponsePayload) -> &str {
    match &response.output[..] {
        [OutputItem::ComputerCall(call)] => call.id.as_deref().expect("a public id"),
        other => panic!("one computer call, not {other:?}"),
    }
}

/// A turn the upstream ends before the call's actions are complete, from an upstream with a native computer tool and
/// from one that calls the `computer` function: in one response, or in a stream that ends with or without the call's
/// `response.output_item.done`. vLLM marks the cut-off function call `completed`, gives it the arguments `{}` in a
/// response and the partial text in a stream, and ends that stream with `response.completed` (probed for #676).
fn cut_off_responses() -> [(&'static str, support::MockResponse); 6] {
    let native = |status: &str| json!({"type": "computer_call", "id": "cu_1", "call_id": "call_1", "status": status});
    let function = |arguments: &str, status: &str| {
        json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "computer", "arguments": arguments,
            "status": status})
    };
    let partial = r#"{"actions": [{"type": "type", "text": "pen"#;
    let ended = |output: Value| {
        json!({"id": "resp_upstream", "object": "response", "model": "test-model", "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"}, "output": output})
    };
    let blocking = |call: Value| support::MockResponse::Json(ended(json!([call])).to_string());
    let stream = |added: Value, rest: Vec<Value>, terminal: &str, output: Value| {
        let mut events = vec![
            json!({"type": "response.created", "response": {"id": "resp_upstream", "status": "in_progress"}}),
            json!({"type": "response.in_progress", "response": {"id": "resp_upstream", "status": "in_progress"}}),
            json!({"type": "response.output_item.added", "output_index": 0, "item": added}),
        ];
        events.extend(rest);
        events.push(json!({"type": terminal, "response": ended(output)}));
        support::MockResponse::Sse(sse(&events))
    };
    let done = |item: Value| json!({"type": "response.output_item.done", "output_index": 0, "item": item});
    let delta = json!({"type": "response.function_call_arguments.delta", "output_index": 0, "item_id": "fc_1",
        "delta": partial});
    let arguments_done = json!({"type": "response.function_call_arguments.done", "output_index": 0,
        "item_id": "fc_1", "arguments": partial});
    [
        ("native, blocking", blocking(native("incomplete"))),
        (
            "native, stream",
            stream(
                native("in_progress"),
                vec![done(native("incomplete"))],
                "response.incomplete",
                json!([native("incomplete")]),
            ),
        ),
        (
            "native, stream without done",
            stream(native("in_progress"), Vec::new(), "response.incomplete", json!([])),
        ),
        ("function, blocking", blocking(function("{}", "completed"))),
        (
            "function, stream",
            stream(
                function("", "in_progress"),
                vec![delta.clone(), arguments_done, done(function(partial, "completed"))],
                "response.completed",
                json!([function("{}", "completed")]),
            ),
        ),
        (
            "function, stream without done",
            stream(
                function("", "in_progress"),
                vec![delta],
                "response.incomplete",
                json!([]),
            ),
        ),
    ]
}

#[tokio::test]
async fn a_computer_call_cut_off_before_its_actions_does_not_block_the_next_turn() {
    for in_conversation in [false, true] {
        for (case, cut_off) in cut_off_responses() {
            let fixture = support::TestFixture::new_with_responses(vec![cut_off, model_response(false, false)]).await;
            let conversation = if in_conversation {
                let handler = &fixture.exec_ctx.conv_handler;
                let created = handler
                    .create("default_tenant", &ConversationMetadata::new(), &[])
                    .await;
                Some(created.unwrap().id)
            } else {
                None
            };
            let mut first = request(!case.ends_with("blocking"));
            first.conversation.clone_from(&conversation);
            let first: ResponsePayload = match ExecuteRequest::new(first, fixture.exec_ctx.clone())
                .run()
                .await
                .unwrap()
            {
                Either::Left(response) => response,
                Either::Right(stream) => {
                    let events = support::streamed_sse_events(&stream.collect::<Vec<_>>().await);
                    let last = events.iter().find(|event| event["type"] == "response.incomplete");
                    let response =
                        &last.unwrap_or_else(|| panic!("{case}: no incomplete response: {events:?}"))["response"];
                    let done = events.iter().find(|event| event["type"] == "response.output_item.done");
                    assert_eq!(
                        done.map(|done| &done["item"]),
                        (!case.ends_with("without done")).then(|| &response["output"][0]),
                        "{case}: the stream and the response agree"
                    );
                    assert!(
                        !events.iter().any(|event| event["type"]
                            .as_str()
                            .is_some_and(|kind| kind.starts_with("response.function_call"))),
                        "{case}: {events:?}"
                    );
                    serde_json::from_value(response.clone()).unwrap()
                }
            };
            assert!(
                matches!(&first.output[..], [OutputItem::ComputerCall(call)] if call.actions.is_none()
                    && call.status != Some(ComputerCallStatus::Completed)),
                "{case}: the client sees the cut-off call: {:?}",
                first.output
            );

            let continuation = |input: Value| {
                let mut next = request(false);
                next.conversation.clone_from(&conversation);
                next.previous_response_id = conversation.is_none().then(|| first.id.clone());
                next.input = serde_json::from_value(input).unwrap();
                next
            };
            // The call asked for nothing, so a screenshot has no call to answer.
            let error = rejection(continuation(json!([screenshot_output()])), fixture.exec_ctx.clone()).await;
            assert!(error.to_string().contains("No tool call found"), "{case}: {error}");
            // Reusing the stored call's id stays refused, with or without the history that holds it.
            let resent = json!([{"type": "computer_call", "id": first_call_id(&first), "call_id": "call_1",
                "status": "completed", "actions": actions()}, screenshot_output()]);
            let error = rejection(continuation(resent.clone()), fixture.exec_ctx.clone()).await;
            assert!(error.to_string().contains("Duplicate item found"), "{case}: {error}");
            let mut unrelated = request(false);
            unrelated.input = serde_json::from_value(resent).unwrap();
            let error = rejection(unrelated, fixture.exec_ctx.clone()).await;
            assert!(
                error.to_string().contains("exactly one of `action` or `actions`"),
                "{case}: {error}"
            );

            let (answer, _) = run(continuation(json!("Try again")), fixture.exec_ctx.clone()).await;
            assert!(matches!(answer.output[0], OutputItem::Message(_)), "{case}");
            let bodies = fixture.request_bodies().await;
            assert_eq!(bodies.len(), 2, "{case}: the retry reached the upstream");
            assert!(!bodies[1].to_string().contains("call_1"), "{case}: {}", bodies[1]);
        }
    }
}

#[tokio::test]
async fn invalid_actions_are_an_error_unless_the_response_was_cut_off_inside_them() {
    for (status, arguments) in [
        // A finished batch is wrong however the response ended.
        ("incomplete", r#"{"actions":[{"type":"zoom"}]}"#),
        // A finished response has no cut-off call.
        ("completed", "{}"),
        ("completed", r#"{"actions": [{"type": "type", "text": "pen"#),
    ] {
        let call = json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "computer",
            "arguments": arguments, "status": "completed"});
        let body = json!({"id": "resp_upstream", "object": "response", "model": "test-model", "status": status,
            "output": [call]});
        let fixture = support::TestFixture::new_with_responses(vec![
            support::MockResponse::Json(body.to_string()),
            support::MockResponse::Sse(function_call_stream_ending(arguments, status)),
        ])
        .await;

        let error = rejection(request(false), fixture.exec_ctx.clone()).await;
        assert!(
            error.to_string().contains("invalid action arguments"),
            "{status} {arguments}: {error}"
        );
        let Either::Right(stream) = ExecuteRequest::new(request(true), fixture.exec_ctx.clone())
            .run()
            .await
            .unwrap()
        else {
            panic!("a streamed response");
        };
        let events = support::streamed_sse_events(&stream.collect::<Vec<_>>().await);
        assert_eq!(
            events.last().unwrap()["type"],
            "error",
            "{status} {arguments}: {events:?}"
        );
        assert!(
            !events.iter().any(|event| event["item"]["status"] == "completed"),
            "no finished call was shown: {events:?}"
        );
    }
}

#[tokio::test]
async fn only_the_last_call_of_a_cut_off_response_may_lack_its_actions() {
    let call = |index: u8, arguments: String| {
        json!({"type": "function_call", "id": format!("fc_{index}"), "call_id": format!("call_{index}"),
            "name": "computer", "arguments": arguments, "status": "completed"})
    };
    let batch = json!({"actions": actions()}).to_string();
    let response = |output: Value| {
        let body = json!({"id": "resp_upstream", "object": "response", "model": "test-model", "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"}, "output": output});
        support::MockResponse::Json(body.to_string())
    };
    let calls = [call(1, "{}".to_owned()), call(2, batch.clone())];
    let mut streamed = vec![
        json!({"type": "response.created", "response": {"id": "resp_upstream", "status": "in_progress"}}),
        json!({"type": "response.in_progress", "response": {"id": "resp_upstream", "status": "in_progress"}}),
    ];
    for (index, call) in calls.iter().enumerate() {
        for kind in ["response.output_item.added", "response.output_item.done"] {
            streamed.push(json!({"type": kind, "output_index": index, "item": call}));
        }
    }
    streamed.push(
        json!({"type": "response.incomplete", "response": {"id": "resp_upstream", "status": "incomplete",
        "incomplete_details": {"reason": "max_output_tokens"}, "output": calls}}),
    );
    let fixture = support::TestFixture::new_with_responses(vec![
        response(json!(calls)),
        support::MockResponse::Sse(sse(&streamed)),
        response(json!([call(1, batch), call(2, "{}".to_owned())])),
    ])
    .await;

    let error = rejection(request(false), fixture.exec_ctx.clone()).await;
    assert!(error.to_string().contains("invalid action arguments"), "{error}");
    let Either::Right(stream) = ExecuteRequest::new(request(true), fixture.exec_ctx.clone())
        .run()
        .await
        .unwrap()
    else {
        panic!("a streamed response");
    };
    let events = support::streamed_sse_events(&stream.collect::<Vec<_>>().await);
    assert_eq!(events.last().unwrap()["type"], "error", "{events:?}");
    let (answer, _) = run(request(false), fixture.exec_ctx.clone()).await;
    assert_eq!(
        serde_json::to_value(&answer.output).unwrap(),
        json!([
            {"type": "computer_call", "id": "cu_1", "call_id": "call_1", "status": "completed", "actions": actions()},
            {"type": "computer_call", "id": "cu_2", "call_id": "call_2", "status": "incomplete"}
        ])
    );
}
