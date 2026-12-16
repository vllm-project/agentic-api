//! The gateway-executed `computer` tool through the executor: the gateway runs the model's actions in a browser and
//! returns the call with its screenshot output, the session follows the response lineage, and a continuation sees
//! earlier screenshots as notes.
use std::fmt::Write;
use std::sync::Arc;

use agentic_core::config::ComputerConfig;
use agentic_core::executor::{ExecuteRequest, ExecutorError};
use agentic_core::test_support::fake_browser::FakeBrowser;
use agentic_core::types::io::{ComputerCallStatus, OutputItem};
use agentic_core::types::request_response::{RequestPayload, ResponsePayload};
use either::Either;
use futures::StreamExt;
use serde_json::{Value, json};
use url::Url;

mod support;

const NOTE: &str = "Screenshot not retained. The screen may have changed since; take a screenshot to see it.";

fn browser_config(browser: &FakeBrowser) -> ComputerConfig {
    ComputerConfig::default()
        .with_endpoint(Some(Url::parse(browser.url()).unwrap()))
        .with_allowed_domains(vec!["example.com".to_owned()])
        .with_start_url(Some(Url::parse("https://example.com/").unwrap()))
}

fn request(stream: bool, tools: &Value) -> RequestPayload {
    serde_json::from_value(json!({
        "model": "test-model", "input": "Count the penguins", "store": true, "stream": stream, "tools": tools
    }))
    .unwrap()
}

fn server_tools() -> Value {
    json!([{"type": "computer", "execution": "server"}])
}

fn actions() -> Value {
    json!([{"type": "click", "button": "left", "keys": null, "x": 12, "y": 34}, {"type": "type", "text": "penguin"}])
}

fn sse(events: &[Value]) -> String {
    let mut stream = String::new();
    for event in events {
        write!(&mut stream, "data: {event}\n\n").unwrap();
    }
    stream.push_str("data: [DONE]\n\n");
    stream
}

/// One model turn: a `computer` function call, or a final message.
fn model_turn(stream: bool, computer: bool) -> support::MockResponse {
    let item = if computer {
        json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "computer",
            "arguments": json!({"actions": actions()}).to_string(), "status": "completed"})
    } else {
        json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": "1 animal", "annotations": []}]})
    };
    if !stream {
        return support::MockResponse::Json(
            json!({"id": "resp_upstream", "object": "response", "model": "test-model", "status": "completed",
                "output": [item]})
            .to_string(),
        );
    }
    let mut added = item.clone();
    added["status"] = json!("in_progress");
    if computer {
        added["arguments"] = json!("");
    } else {
        added["content"] = json!([]);
    }
    support::MockResponse::Sse(sse(&[
        json!({"type": "response.created", "response": {"id": "resp_upstream", "status": "in_progress"}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": added}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        json!({"type": "response.completed", "response": {"id": "resp_upstream", "status": "completed",
            "output": [item]}}),
    ]))
}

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

fn types(response: &ResponsePayload) -> Vec<String> {
    response
        .output
        .iter()
        .map(|item| serde_json::to_value(item).unwrap()["type"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn the_gateway_runs_the_computer_loop_blocking_and_streaming() {
    for stream in [false, true] {
        let browser = FakeBrowser::start().await;
        let fixture = support::TestFixture::new_with_context(
            vec![model_turn(stream, true), model_turn(stream, false)],
            |context| context.computer(browser_config(&browser)),
        )
        .await;
        let (response, events) = run(request(stream, &server_tools()), fixture.exec_ctx.clone()).await;

        assert_eq!(types(&response), ["computer_call", "computer_call_output", "message"]);
        assert_eq!(support::output_text(&response), "1 animal");
        assert_eq!(
            serde_json::to_value(&response.output[0]).unwrap(),
            json!({"type": "computer_call", "id": "cu_1", "call_id": "call_1", "status": "completed",
                "actions": actions()})
        );
        assert_eq!(
            serde_json::to_value(&response.output[1]).unwrap(),
            json!({"type": "computer_call_output", "id": "cuo_1", "call_id": "call_1",
                "output": {"type": "computer_screenshot"}, "status": "completed"}),
            "the client receives the output without the screenshot"
        );
        assert_eq!(
            serde_json::to_value(&response.tools).unwrap(),
            server_tools(),
            "the extension is echoed as sent"
        );
        assert!(browser.methods().iter().any(|method| method == "Input.insertText"));

        let requests = fixture.request_bodies().await;
        assert_eq!(
            requests.len(),
            2,
            "the gateway answers the call and asks the model again"
        );
        let output = requests[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .expect("the call's output");
        assert!(
            output.get("status").is_none(),
            "vLLM fails on id, status and content together: {output}"
        );
        let parts = output["output"].as_array().expect("text and image parts");
        assert_eq!(parts[0]["type"], "input_text");
        assert!(
            parts[0]["text"]
                .as_str()
                .unwrap()
                .contains("Ran 2 of 2 actions. The page is https://example.com/.")
        );
        assert_eq!(parts[1]["type"], "input_image");
        assert!(
            parts[1]["image_url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/jpeg;base64,")
        );

        if stream {
            let items: Vec<(String, String, String)> = events
                .iter()
                .filter(|event| {
                    event["type"]
                        .as_str()
                        .is_some_and(|kind| kind.starts_with("response.output_item"))
                })
                .map(|event| {
                    (
                        event["type"].as_str().unwrap().to_owned(),
                        event["item"]["type"].as_str().unwrap().to_owned(),
                        event["output_index"].to_string(),
                    )
                })
                .collect();
            let expected: Vec<(String, String, String)> = [
                ("response.output_item.added", "computer_call", "0"),
                ("response.output_item.done", "computer_call", "0"),
                ("response.output_item.added", "computer_call_output", "1"),
                ("response.output_item.done", "computer_call_output", "1"),
                ("response.output_item.added", "message", "2"),
                ("response.output_item.done", "message", "2"),
            ]
            .into_iter()
            .map(|(kind, item, index)| (kind.to_owned(), item.to_owned(), index.to_owned()))
            .collect();
            assert_eq!(items, expected);
            assert!(
                !events.iter().any(|event| event["type"]
                    .as_str()
                    .is_some_and(|kind| kind.starts_with("response.function_call"))),
                "the model's function call is never shown"
            );
        }
    }
}

#[tokio::test]
async fn a_continuation_keeps_the_browser_and_sees_earlier_screenshots_as_notes() {
    let browser = FakeBrowser::start().await;
    let fixture = support::TestFixture::new_with_context(
        vec![
            model_turn(false, true),
            model_turn(false, false),
            model_turn(false, true),
            model_turn(false, false),
            model_turn(false, true),
            model_turn(false, false),
        ],
        |context| context.computer(browser_config(&browser)),
    )
    .await;
    let (first, _) = run(request(false, &server_tools()), fixture.exec_ctx.clone()).await;

    let mut continuation = request(false, &server_tools());
    continuation.previous_response_id = Some(first.id.clone());
    continuation.input = serde_json::from_value(json!("Now count the seals")).unwrap();
    let (second, _) = run(continuation.clone(), fixture.exec_ctx.clone()).await;
    assert_eq!(types(&second), ["computer_call", "computer_call_output", "message"]);
    assert_eq!(browser.sessions(), 1, "the continuation drives the same browser");

    let requests = fixture.request_bodies().await;
    let history = requests[2]["input"].as_array().unwrap();
    let earlier = history
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .expect("the stored output, lowered for the model");
    assert_eq!(
        earlier["output"], NOTE,
        "a stored screenshot without an image reaches the model as a note"
    );
    assert!(
        earlier.get("id").is_none(),
        "OpenAI accepts only fc-prefixed output ids: {earlier}"
    );

    // A second continuation of the same parent is a fork: it gets its own browser.
    let (fork, _) = run(continuation, fixture.exec_ctx.clone()).await;
    assert_eq!(types(&fork), ["computer_call", "computer_call_output", "message"]);
    assert_eq!(browser.sessions(), 2);
    let ComputerCallStatus::Completed = response_status(&fork) else {
        panic!("the fork's call completes");
    };
}

fn response_status(response: &ResponsePayload) -> ComputerCallStatus {
    match &response.output[0] {
        OutputItem::ComputerCall(call) => call.status.unwrap(),
        other => panic!("a computer_call, not {other:?}"),
    }
}

#[tokio::test]
async fn server_execution_needs_a_configured_browser_and_files_for_kept_screenshots() {
    let fixture = support::TestFixture::new_with_responses(Vec::new()).await;
    let error = rejection(request(false, &server_tools()), fixture.exec_ctx.clone()).await;
    assert!(error.to_string().contains("no browser configured"), "{error}");

    let browser = FakeBrowser::start().await;
    let fixture =
        support::TestFixture::new_with_context(Vec::new(), |context| context.computer(browser_config(&browser))).await;
    let error = rejection(
        request(
            false,
            &json!([{"type": "computer", "execution": "server", "screenshot": "file"}]),
        ),
        fixture.exec_ctx.clone(),
    )
    .await;
    assert!(error.to_string().contains("requires the Files API"), "{error}");
    let error = rejection(
        request(false, &json!([{"type": "computer", "screenshot": "file"}])),
        fixture.exec_ctx.clone(),
    )
    .await;
    assert!(
        error.to_string().contains("requires \"execution\": \"server\""),
        "{error}"
    );
    assert_eq!(fixture.request_bodies().await.len(), 0, "refused before inference");
    assert_eq!(browser.sessions(), 0);
}

#[tokio::test]
async fn a_replayed_server_output_without_an_image_is_accepted_only_for_server_execution() {
    let replay = json!([
        {"type": "message", "role": "user", "content": "Count the penguins"},
        {"type": "computer_call", "id": "cu_1", "call_id": "call_1", "status": "completed", "actions": actions()},
        {"type": "computer_call_output", "id": "cuo_1", "call_id": "call_1",
            "output": {"type": "computer_screenshot"}, "status": "completed"}
    ]);
    let browser = FakeBrowser::start().await;
    let fixture = support::TestFixture::new_with_context(vec![model_turn(false, false)], |context| {
        context.computer(browser_config(&browser))
    })
    .await;
    let mut server = request(false, &server_tools());
    server.store = false;
    server.input = serde_json::from_value(replay.clone()).unwrap();
    let (answer, _) = run(server, fixture.exec_ctx.clone()).await;
    assert_eq!(support::output_text(&answer), "1 animal");
    let requests = fixture.request_bodies().await;
    let output = requests[0]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .unwrap();
    assert_eq!(output["output"], NOTE);

    let mut client = request(false, &json!([{"type": "computer"}]));
    client.store = false;
    client.input = serde_json::from_value(replay).unwrap();
    let error = rejection(client, fixture.exec_ctx.clone()).await;
    assert!(error.to_string().contains("exactly one of"), "{error}");
}

#[tokio::test]
async fn a_malformed_batch_is_an_incomplete_empty_call_that_a_continuation_accepts() {
    let browser = FakeBrowser::start().await;
    let malformed = support::MockResponse::Json(
        json!({"id": "resp_upstream", "object": "response", "model": "test-model", "status": "completed",
            "output": [{"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "computer",
                "arguments": "{\"actions\": [{\"type\": \"teleport\"}]}", "status": "completed"}]})
        .to_string(),
    );
    let fixture = support::TestFixture::new_with_context(
        vec![malformed, model_turn(false, false), model_turn(false, false)],
        |context| context.computer(browser_config(&browser)),
    )
    .await;
    let (first, _) = run(request(false, &server_tools()), fixture.exec_ctx.clone()).await;
    assert_eq!(
        serde_json::to_value(&first.output[0]).unwrap(),
        json!({"type": "computer_call", "id": "cu_1", "call_id": "call_1", "status": "incomplete", "actions": []})
    );
    assert_eq!(first.output[1].id(), Some("cuo_1"));
    assert_eq!(browser.sessions(), 0, "nothing ran");

    let mut continuation = request(false, &server_tools());
    continuation.previous_response_id = Some(first.id.clone());
    continuation.input = serde_json::from_value(json!("Try again")).unwrap();
    let (answer, _) = run(continuation, fixture.exec_ctx.clone()).await;
    assert_eq!(support::output_text(&answer), "1 animal");
}

#[tokio::test]
async fn a_turn_without_the_computer_tool_keeps_the_lineages_browser() {
    let browser = FakeBrowser::start().await;
    let fixture = support::TestFixture::new_with_context(
        vec![
            model_turn(false, true),
            model_turn(false, false),
            model_turn(false, false),
            model_turn(false, true),
            model_turn(false, false),
        ],
        |context| context.computer(browser_config(&browser)),
    )
    .await;
    let (first, _) = run(request(false, &server_tools()), fixture.exec_ctx.clone()).await;
    let mut chat = request(false, &json!([]));
    chat.previous_response_id = Some(first.id.clone());
    chat.input = serde_json::from_value(json!("Thanks")).unwrap();
    let (middle, _) = run(chat, fixture.exec_ctx.clone()).await;
    let mut again = request(false, &server_tools());
    again.previous_response_id = Some(middle.id.clone());
    again.input = serde_json::from_value(json!("Count again")).unwrap();
    let (last, _) = run(again, fixture.exec_ctx.clone()).await;
    assert_eq!(types(&last), ["computer_call", "computer_call_output", "message"]);
    assert_eq!(
        browser.sessions(),
        1,
        "the browser follows the lineage through the tool-less turn"
    );
}

#[tokio::test]
async fn a_continuation_that_fails_leaves_the_browser_to_a_retry() {
    let browser = FakeBrowser::start().await;
    let fixture = support::TestFixture::new_with_context(
        vec![
            model_turn(false, true),
            model_turn(false, false),
            support::MockResponse::Status(503, json!({"error": {"message": "overloaded"}}).to_string()),
            model_turn(false, true),
            model_turn(false, false),
        ],
        |context| context.computer(browser_config(&browser)),
    )
    .await;
    let (first, _) = run(request(false, &server_tools()), fixture.exec_ctx.clone()).await;
    let mut continuation = request(false, &server_tools());
    continuation.previous_response_id = Some(first.id.clone());
    continuation.input = serde_json::from_value(json!("Summarize")).unwrap();
    assert!(
        ExecuteRequest::new(continuation.clone(), fixture.exec_ctx.clone())
            .run()
            .await
            .is_err()
    );

    let (retry, _) = run(continuation, fixture.exec_ctx.clone()).await;
    assert_eq!(types(&retry), ["computer_call", "computer_call_output", "message"]);
    assert_eq!(
        browser.sessions(),
        1,
        "the failed continuation did not strand the browser"
    );
}

/// A streamed model turn that calls `computer` twice.
fn two_calls_turn() -> support::MockResponse {
    let calls: Vec<Value> = (1..=2)
        .map(|n| {
            json!({"type": "function_call", "id": format!("fc_{n}"), "call_id": format!("call_{n}"), "name": "computer",
                "arguments": json!({"actions": [{"type": "wait"}]}).to_string(), "status": "completed"})
        })
        .collect();
    let mut events =
        vec![json!({"type": "response.created", "response": {"id": "resp_upstream", "status": "in_progress"}})];
    for (index, call) in calls.iter().enumerate() {
        let mut added = call.clone();
        added["status"] = json!("in_progress");
        added["arguments"] = json!("");
        events.push(json!({"type": "response.output_item.added", "output_index": index, "item": added}));
        events.push(json!({"type": "response.output_item.done", "output_index": index, "item": call}));
    }
    events.push(
        json!({"type": "response.completed", "response": {"id": "resp_upstream", "status": "completed",
        "output": calls}}),
    );
    support::MockResponse::Sse(sse(&events))
}

#[tokio::test]
async fn two_calls_in_one_round_run_in_one_browser_and_stream_in_output_order() {
    let browser = FakeBrowser::start().await;
    let fixture = support::TestFixture::new_with_context(vec![two_calls_turn(), model_turn(true, false)], |context| {
        context.computer(browser_config(&browser))
    })
    .await;
    let (response, events) = run(request(true, &server_tools()), fixture.exec_ctx.clone()).await;

    let output: Vec<Value> = response
        .output
        .iter()
        .map(|item| serde_json::to_value(item).unwrap())
        .collect();
    let calls = |kind: &str| -> Vec<&str> {
        output
            .iter()
            .filter(|item| item["type"] == kind)
            .map(|item| item["call_id"].as_str().unwrap())
            .collect()
    };
    assert_eq!(calls("computer_call"), ["call_1", "call_2"], "{output:?}");
    assert_eq!(calls("computer_call_output"), ["call_1", "call_2"], "{output:?}");
    assert_eq!(output.last().unwrap()["type"], "message");
    assert_eq!(browser.sessions(), 1, "both calls share the response's browser");

    // Every streamed item is added then done at its own index, and the indexes are the final output's positions.
    let mut streamed = Vec::new();
    for event in &events {
        let kind = event["type"].as_str().unwrap_or_default();
        if kind == "response.output_item.added" {
            assert_eq!(event["output_index"], streamed.len(), "{event}");
            streamed.push(event["item"]["type"].clone());
        } else if kind == "response.output_item.done" {
            assert_eq!(event["output_index"], streamed.len() - 1, "{event}");
            assert_eq!(
                event["item"],
                output[streamed.len() - 1],
                "the done item is the final output's item"
            );
        }
    }
    let final_types: Vec<Value> = output.iter().map(|item| item["type"].clone()).collect();
    assert_eq!(streamed, final_types);
}
