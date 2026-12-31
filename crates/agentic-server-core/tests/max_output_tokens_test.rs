//! `max_output_tokens` bounds a whole response, so the rounds of a built-in tool loop share it.
//!
//! `record_max_output_tokens_cassettes.sh` records `OpenAI` and the gateway in front of vLLM, which the first two tests
//! pin.

use std::fmt::Write as _;
use std::sync::Arc;

use agentic_core::executor::{ConversationHandler, ExecuteRequest, ExecutionContext, ResponseHandler};
use agentic_core::storage::{ConversationStore, ResponseStore};
use agentic_core::test_support::TestContext;
use agentic_core::tool::WebSearchHandler;
use agentic_core::types::io::ResponsesInput;
use agentic_core::types::request_response::{RequestPayload, ResponsePayload};
use axum::response::IntoResponse;
use either::Either;
use futures::StreamExt;
use serde_json::{Value, json};
use support::{MockResponse, MockServer, Search, Turn};

mod support;

async fn execution_context(llm_url: &str, search_url: &str) -> Arc<ExecutionContext> {
    let pool = support::setup_pool().await;
    let client = Arc::new(reqwest::Client::new());
    Arc::new(
        TestContext::new(llm_url.to_owned())
            .handlers(
                ConversationHandler::new(ConversationStore::new(Arc::clone(&pool))),
                ResponseHandler::new(ResponseStore::new(pool)),
            )
            .client(Arc::clone(&client))
            .gateway_executor(Arc::new(WebSearchHandler::with_api_key(
                client,
                "test-key".to_owned(),
                search_url,
            )))
            .build()
            .await,
    )
}

fn request(max_output_tokens: Option<u32>, stream: bool) -> RequestPayload {
    RequestPayload {
        model: "test-model".into(),
        input: ResponsesInput::Text("search, then answer".to_owned()),
        store: true,
        stream,
        tools: Some(serde_json::from_value(json!([{"type": "web_search"}])).unwrap()),
        max_output_tokens,
        ..Default::default()
    }
}

fn usage(output_tokens: u32) -> Value {
    json!({"input_tokens": 10, "output_tokens": output_tokens, "total_tokens": 10 + output_tokens})
}

/// One upstream round that calls `web_search`, reporting `output_tokens`.
fn search_round(call_id: &str, output_tokens: Option<u32>, stream: bool) -> MockResponse {
    let call = json!({"id": format!("fc_{call_id}"), "type": "function_call", "call_id": call_id,
        "name": "web_search", "arguments": r#"{"query":"vllm"}"#, "status": "completed"});
    round(&call, output_tokens, stream)
}

fn answer_round(output_tokens: Option<u32>, stream: bool) -> MockResponse {
    let message = json!({"id": "msg_answer", "type": "message", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": "answer", "annotations": []}]});
    round(&message, output_tokens, stream)
}

fn round(item: &Value, output_tokens: Option<u32>, stream: bool) -> MockResponse {
    let response = json!({"id": "resp_round", "object": "response", "created_at": 0, "model": "test-model",
        "status": "completed", "output": [item], "usage": output_tokens.map(usage)});
    if !stream {
        return MockResponse::Json(response.to_string());
    }
    let events = [
        json!({"type": "response.created", "response": {"id": "resp_round", "status": "in_progress"}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": item}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        json!({"type": "response.completed", "response": response}),
    ];
    let mut body = String::new();
    for event in events {
        write!(body, "data: {event}\n\n").unwrap();
    }
    MockResponse::Sse(body + "data: [DONE]\n\n")
}

/// Runs the request and returns its response, taken from the terminal event of a stream.
async fn run(payload: RequestPayload, rounds: Vec<MockResponse>) -> (ResponsePayload, Vec<Value>) {
    let (search_url, search) = support::search_server(Search::Answers).await;
    let llm = MockServer::start_deque(rounds).await;
    let exec_ctx = execution_context(llm.url(), &search_url).await;
    let response = match ExecuteRequest::new(payload, exec_ctx).run().await.unwrap() {
        Either::Left(response) => response,
        Either::Right(stream) => {
            let chunks: Vec<String> = stream.collect().await;
            let terminal = support::streamed_sse_events(&chunks).pop().expect("a terminal event");
            assert_eq!(
                terminal["type"],
                format!("response.{}", terminal["response"]["status"].as_str().unwrap())
            );
            serde_json::from_value(terminal["response"].clone()).unwrap()
        }
    };
    search.abort();
    (response, llm.request_bodies().await)
}

/// The turns of one leg, recorded in front of `source`.
fn recording(leg: &str, source: &str) -> Vec<Turn> {
    support::load_cassette(&format!(
        "{}/tests/cassettes/max_output_tokens/max-output-tokens-{leg}-{source}-nonstreaming.yaml",
        env!("CARGO_MANIFEST_DIR")
    ))
    .turns
}

/// One leg of the recording: the limit that was sent, and `OpenAI`'s response.
fn openai(leg: &str) -> (i64, Value) {
    let turn = recording(leg, "openai-reference-gpt-5.6-sol").remove(0);
    let limit = turn.request.body.max_output_tokens.unwrap();
    (i64::try_from(limit).unwrap(), turn.response.body.unwrap())
}

fn limits_sent(bodies: &[Value]) -> Vec<Value> {
    bodies.iter().map(|body| body["max_output_tokens"].clone()).collect()
}

/// The model writes a list, calls an MCP tool and writes the list again. The limit is above one list and below two.
#[test]
fn openai_counts_the_limit_over_both_rounds() {
    let (_, control) = openai("control");
    let (limit, limited) = openai("limited");
    let whole_answer = control["usage"]["output_tokens"].as_i64().unwrap();
    assert!(whole_answer / 2 < limit && limit < whole_answer);

    assert_eq!(control["status"], "completed");
    assert_eq!(limited["status"], "incomplete");
    assert_eq!(limited["incomplete_details"]["reason"], "max_output_tokens");
    assert_eq!(limited["usage"]["output_tokens"], limit);
    let items: Vec<_> = limited["output"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| (&item["type"], &item["status"]))
        .collect();
    assert_eq!(
        items[items.len() - 3..],
        [
            (&json!("message"), &json!("completed")),
            (&json!("mcp_call"), &json!("completed")),
            (&json!("message"), &json!("incomplete")),
        ]
    );
}

/// Serves the MCP tools and the call result of a recorded response.
async fn recorded_mcp_server(output: &Value) -> String {
    let item = |kind: &str| {
        let items = output.as_array().unwrap();
        items.iter().find(|item| item["type"] == kind).unwrap().clone()
    };
    let (mut list, call) = (item("mcp_list_tools"), item("mcp_call"));
    for tool in list["tools"].as_array_mut().unwrap() {
        tool["inputSchema"] = tool["input_schema"].take();
    }
    let app = axum::Router::new().route(
        "/mcp",
        axum::routing::post(move |axum::Json(request): axum::Json<Value>| async move {
            let result = match request["method"].as_str().unwrap() {
                "initialize" => json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                    "serverInfo": {"name": "recorded", "version": "0"}}),
                "tools/list" => json!({"tools": list["tools"]}),
                "tools/call" => json!({"content": [{"type": "text", "text": call["output"]}], "isError": false}),
                _ => return http::StatusCode::ACCEPTED.into_response(),
            };
            axum::Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result})).into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// The gateway in front of vLLM. `limited` ends inside the round after the MCP call. In `exhausted` the round with the
/// call takes the whole limit.
#[tokio::test]
async fn vllm_is_asked_for_what_the_tool_call_left() {
    for (leg, rounds) in [("limited", 2), ("exhausted", 1)] {
        let client = recording(leg, "gateway-Qwen-Qwen3-0.6B").remove(0);
        let upstream = recording(leg, "gateway-upstream-Qwen-Qwen3-0.6B");
        assert_eq!(upstream.len(), rounds, "{leg}");

        // Every round was sent the limit minus what vLLM had reported for the rounds before it.
        let limit = client.request.body.max_output_tokens.unwrap();
        let mut left = limit;
        for round in &upstream {
            assert_eq!(round.request.body.max_output_tokens, Some(left), "{leg}");
            left -= round.response.body.as_ref().unwrap()["usage"]["output_tokens"]
                .as_u64()
                .unwrap();
        }
        assert_eq!(left, 0, "{leg}");

        let recorded = client.response.body.unwrap();
        let mut request = json!({"model": "test-model", "input": client.request.body.input, "store": true,
            "stream": false, "tools": client.request.body.tools, "max_output_tokens": limit});
        request["tools"][0]["server_url"] = json!(recorded_mcp_server(&recorded["output"]).await);
        let answers = upstream.iter().map(MockResponse::from_turn).collect();
        let fixture = support::TestFixture::new_with_responses(answers).await;
        let request = serde_json::from_value(request).unwrap();
        let response = support::unwrap_blocking(
            ExecuteRequest::new(request, Arc::clone(&fixture.exec_ctx))
                .run()
                .await
                .unwrap(),
        );

        let sent: Vec<_> = upstream
            .iter()
            .map(|round| json!(round.request.body.max_output_tokens))
            .collect();
        assert_eq!(limits_sent(&fixture.request_bodies().await), sent, "{leg}");
        let response = serde_json::to_value(&response).unwrap();
        for replayed in [&recorded, &response] {
            assert_eq!(replayed["status"], "incomplete", "{leg}");
            assert_eq!(replayed["incomplete_details"]["reason"], "max_output_tokens", "{leg}");
            assert_eq!(replayed["usage"]["output_tokens"], limit, "{leg}");
            assert_eq!(replayed["max_output_tokens"], limit, "{leg}");
            let output = replayed["output"].as_array().unwrap();
            let call = output.iter().find(|item| item["type"] == "mcp_call").unwrap();
            assert_eq!(call["status"], "completed", "{leg}");
        }
    }
}

#[tokio::test]
async fn a_round_after_a_tool_call_gets_what_the_earlier_rounds_left() {
    for stream in [false, true] {
        let rounds = vec![
            search_round("a", Some(60), stream),
            search_round("b", Some(25), stream),
            answer_round(Some(15), stream),
        ];
        let (response, bodies) = run(request(Some(100), stream), rounds).await;

        assert_eq!(
            limits_sent(&bodies),
            [json!(100), json!(40), json!(15)],
            "stream={stream}"
        );
        assert_eq!(response.status, "completed");
        assert_eq!(response.usage.unwrap().output_tokens, 100);
        assert_eq!(
            response.standard_fields.max_output_tokens,
            Some(100),
            "the response echoes the client's limit"
        );
    }
}

#[tokio::test]
async fn a_tool_call_that_uses_up_the_limit_ends_the_response_as_incomplete() {
    for stream in [false, true] {
        // The second round would succeed; it must not be asked for.
        let rounds = vec![search_round("a", Some(100), stream), answer_round(Some(1), stream)];
        let (response, bodies) = run(request(Some(100), stream), rounds).await;

        assert_eq!(
            bodies.len(),
            1,
            "no tokens are left for another round (stream={stream})"
        );
        assert_eq!(response.status, "incomplete");
        assert_eq!(
            response.incomplete_details.unwrap().reason.as_deref(),
            Some("max_output_tokens")
        );
        let output = serde_json::to_value(&response.output).unwrap();
        assert_eq!(
            output[0]["type"], "web_search_call",
            "the finished call stays in the output"
        );
        assert_eq!(output.as_array().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn requests_without_a_limit_and_upstreams_without_usage_are_unchanged() {
    let rounds = vec![search_round("a", Some(60), false), answer_round(Some(60), false)];
    let (response, bodies) = run(request(None, false), rounds).await;
    assert_eq!(limits_sent(&bodies), [Value::Null, Value::Null]);
    assert_eq!(response.status, "completed");

    let rounds = vec![search_round("a", None, false), answer_round(None, false)];
    let (response, bodies) = run(request(Some(100), false), rounds).await;
    assert_eq!(limits_sent(&bodies), [json!(100), json!(100)]);
    assert_eq!(response.status, "completed");
}
