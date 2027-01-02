//! Recorded output cut off by `max_output_tokens`, each followed by a text-only turn
//! (`record_responses_api_cassettes.sh`, scenario `cut-off`, and `record_cut_off_gateway_tools.py`).
use std::sync::Arc;

use agentic_core::executor::ExecutionContext;
use agentic_core::tool::WebSearchHandler;
use agentic_core::types::request_response::RequestPayload;
use futures::FutureExt;
use serde_json::{Value, json};
use tokio::sync::Notify;

mod support;

const CASES: [&str; 4] = ["function", "custom", "shell", "message"];

/// Each case with its cut-off turn and the turn that continues it, in recorded order.
fn recording(name: &str, cases: &[&'static str]) -> Vec<(&'static str, [support::Turn; 2])> {
    let path = format!("{}/tests/cassettes/responses/{name}.yaml", env!("CARGO_MANIFEST_DIR"));
    let mut turns = support::load_cassette(&path).turns.into_iter();
    let cases = cases
        .iter()
        .map(|case| (*case, [turns.next().unwrap(), turns.next().unwrap()]))
        .collect();
    assert!(turns.next().is_none(), "{name}: unexpected turns");
    cases
}

fn final_response(turn: &support::Turn) -> Value {
    match &turn.response.body {
        Some(body) => body.clone(),
        None => support::recorded_named_sse_events(turn).pop().unwrap()["response"].take(),
    }
}

fn cut_off_item(response: &Value) -> &Value {
    response["output"].as_array().unwrap().last().unwrap()
}

/// The response status, the cut-off item's type and status, and the HTTP status of the next turn.
fn outcome([cut_off, next]: &[support::Turn; 2]) -> Value {
    let response = final_response(cut_off);
    let item = cut_off_item(&response);
    json!([
        response["status"],
        item["type"],
        item["status"],
        next.response.status_code
    ])
}

#[test]
fn the_recorded_gateway_stream_matches_the_reference_except_for_shell() {
    let reference = recording("response-cut-off-stream-openai", &CASES);
    let gateway = recording("response-cut-off-stream-gateway", &CASES);
    for ((case, reference), (_, gateway)) in reference.iter().zip(&gateway) {
        let (reference, gateway) = (outcome(reference), outcome(gateway));
        if *case == "shell" {
            assert_eq!(reference, json!(["incomplete", "shell_call", "completed", 400]));
            assert_eq!(gateway, json!(["incomplete", "shell_call", "incomplete", 200]));
        } else {
            assert_eq!(gateway, reference, "{case}");
        }
    }
}

/// vLLM's blocking response reports a cut-off call as the text generated so far.
#[test]
fn the_recorded_blocking_gateway_keeps_the_cut_off_text() {
    for (case, turns) in recording("response-cut-off-gateway", &CASES) {
        assert_eq!(
            outcome(&turns),
            json!(["incomplete", "message", "incomplete", 200]),
            "{case}"
        );
        let response = final_response(&turns[0]);
        let text = &cut_off_item(&response)["content"][0]["text"];
        assert!(text.as_str().is_some_and(|text| !text.is_empty()), "{case}");
    }
}

fn request(turn: &support::Turn, previous_response_id: Option<&str>) -> RequestPayload {
    let body = &turn.request.body;
    serde_json::from_value(json!({
        "model": body.model, "input": body.input, "store": body.store, "stream": body.stream, "tools": body.tools,
        "max_output_tokens": body.max_output_tokens, "previous_response_id": previous_response_id
    }))
    .unwrap()
}

/// Not `shell`: `OpenAI` marks its cut-off call `completed` and refuses the next turn.
#[tokio::test]
async fn a_reference_cut_off_item_passes_through_and_the_next_turn_succeeds() {
    for name in ["response-cut-off-openai", "response-cut-off-stream-openai"] {
        for (case, turns) in recording(name, &CASES).into_iter().filter(|(case, _)| *case != "shell") {
            let fixture = support::TestFixture::new(&turns.each_ref()).await;
            let [cut_off, next] = &turns;

            let (first, _) = support::run_to_end(request(cut_off, None), &fixture.exec_ctx).await;
            assert_eq!(first.status, "incomplete", "{name} {case}");
            let actual = serde_json::to_value(first.output.last()).unwrap();
            let response = final_response(cut_off);
            let expected = cut_off_item(&response);
            assert_eq!(actual["status"], "incomplete", "{name} {case}");
            for field in ["type", "call_id", "name", "arguments", "input"] {
                assert_eq!(actual[field], expected[field], "{name} {case} {field}");
            }
            assert_eq!(
                actual["content"][0]["text"], expected["content"][0]["text"],
                "{name} {case}"
            );

            let (answer, _) = support::run_to_end(request(next, Some(&first.id)), &fixture.exec_ctx).await;
            assert_eq!(answer.status, "completed", "{name} {case}");
        }
    }
}

/// What vLLM streamed to the gateway, which declares the tools as functions.
#[tokio::test]
async fn a_recorded_cut_off_gateway_call_never_runs_and_is_stored_as_streamed() {
    let searched = Arc::new(Notify::new());
    let (search_url, search_server) = support::search_server(support::Search::Hangs(Arc::clone(&searched))).await;
    let docs = support::mcp::Records::spawn(&["microsoft_docs_search"]).await;

    for (kind, turns) in recording(
        "response-cut-off-gateway-tools-stream-vllm",
        &["web_search_call", "mcp_call"],
    ) {
        let fixture = support::TestFixture::new(&turns.each_ref()).await;
        let mut ctx = ExecutionContext::clone(&fixture.exec_ctx);
        ctx.gateway_executors.insert(Arc::new(WebSearchHandler::with_api_key(
            Arc::new(reqwest::Client::new()),
            "search-key".to_owned(),
            &search_url,
        )));
        let ctx = Arc::new(ctx);
        let tool = match kind {
            "mcp_call" => docs.tool("microsoft_learn", &json!("never")),
            _ => json!({"type": "web_search"}),
        };
        let client_request = |input: &[Value], previous_response_id: Option<&str>| -> RequestPayload {
            serde_json::from_value(
                json!({"model": "test-model", "stream": true, "store": true, "tools": [tool],
                "input": input, "previous_response_id": previous_response_id}),
            )
            .unwrap()
        };
        let [prompt, continued] = turns.each_ref().map(|turn| turn.request.body.input.as_array().unwrap());

        let (cut_off, events) = support::run_to_end(client_request(prompt, None), &ctx).await;
        assert_eq!(cut_off.status, "incomplete", "{kind}");
        let output = serde_json::to_value(&cut_off.output).unwrap();
        let call = output.as_array().unwrap().last().unwrap();
        assert_eq!((&call["type"], &call["status"]), (&json!(kind), &json!("failed")));

        let streamed: Value = events
            .iter()
            .filter(|event| event["type"] == "response.output_item.done")
            .map(|event| event["item"].clone())
            .collect();
        let stored = ctx.resp_handler.get_snapshot(&cut_off.id).await.unwrap();
        assert_eq!(streamed, output, "{kind}");
        assert_eq!(serde_json::to_value(&stored.output).unwrap(), output, "{kind}");

        let question = &continued[continued.len() - 1..];
        let (answer, _) = support::run_to_end(client_request(question, Some(&cut_off.id)), &ctx).await;
        assert_eq!(answer.status, "completed", "{kind}");
        assert_eq!(fixture.request_bodies().await[1]["input"], json!(continued), "{kind}");
    }
    assert!(searched.notified().now_or_never().is_none(), "the search ran");
    assert!(docs.calls().await.is_empty(), "the MCP tool ran");
    search_server.abort();
}
