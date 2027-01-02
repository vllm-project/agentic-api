//! Recorded search turns that need more rounds than one Messages request runs.
#[allow(dead_code)]
mod common;

use std::sync::Arc;

use agentic_core::executor::MessagesResultKey;
use agentic_core::test_support::TestContext;
use agentic_core::tool::WebSearchHandler;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const CASSETTES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../agentic-server-core/tests/cassettes/messages/pause-turn"
);
/// The recorder's key, so the replay can open the recorded search results.
const RESULT_KEY: &[u8] = b"recorded-pause-turn-result-key-0123456789";

/// The paused exchange and its continuation.
fn load(recording: &str) -> [Value; 2] {
    let path = format!("{CASSETTES}/messages-pause-turn-{recording}-nonstreaming.yaml");
    let mut cassette: Value = serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    serde_json::from_value(cassette["turns"].take()).unwrap()
}

fn count(content: &Value, kind: &str) -> usize {
    let blocks = content.as_array().unwrap();
    blocks.iter().filter(|block| block["type"] == kind).count()
}

#[test]
fn recorded_turns_pause_after_ten_searches_and_continue() {
    // Anthropic's content ends with the next call, which the continuation runs; the gateway's with the last result.
    for (recording, paused_calls) in [("anthropic", 11), ("Qwen-Qwen3-30B-A3B-GPTQ-Int4", 10)] {
        let [paused, finished] = load(recording);
        let content = &paused["response"]["body"]["content"];
        assert_eq!(paused["response"]["body"]["stop_reason"], "pause_turn", "{recording}");
        assert_eq!(count(content, "server_tool_use"), paused_calls, "{recording}");
        assert_eq!(count(content, "web_search_tool_result"), 10, "{recording}");

        let sent_back = finished["request"]["body"]["messages"].as_array().unwrap();
        assert_eq!(sent_back.len(), 2, "{recording}: no new user message");
        assert_eq!(
            sent_back[1],
            json!({"role":"assistant","content":content}),
            "{recording}"
        );

        let content = &finished["response"]["body"]["content"];
        assert_eq!(finished["response"]["body"]["stop_reason"], "end_turn", "{recording}");
        assert_eq!(count(content, "server_tool_use"), 12 - paused_calls, "{recording}");
        assert_eq!(count(content, "web_search_tool_result"), 2, "{recording}");
    }
}

#[tokio::test]
async fn the_recorded_continuation_restores_every_search_for_the_model() {
    let [_, finished] = load("Qwen-Qwen3-30B-A3B-GPTQ-Int4");
    let (sender, mut requests) = mpsc::channel(1);
    let app = Router::new().route(
        "/v1/messages",
        post(async move |Json(request): Json<Value>| {
            sender.send(request).await.unwrap();
            Json(json!({
                "id":"msg_done", "type":"message", "role":"assistant", "model":"scripted",
                "content":[{"type":"text","text":"DONE"}], "stop_reason":"end_turn",
                "usage":{"input_tokens":1,"output_tokens":1}
            }))
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let provider = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut state = common::test_state(&common::test_config(&url)).await;
    let search = WebSearchHandler::with_api_key(Arc::default(), "test-key".to_owned(), &url);
    let context = TestContext::new(&url)
        .gateway_executor(Arc::new(search))
        .messages_result_key(MessagesResultKey::from_secret(RESULT_KEY).unwrap());
    state.exec_ctx = Arc::new(context.build().await);
    let (url, gateway) = common::spawn_gateway(state).await;

    let response = reqwest::Client::new()
        .post(format!("{url}/v1/messages"))
        .json(&finished["request"]["body"])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);

    let request = requests.recv().await.unwrap();
    let rounds = &request["messages"].as_array().unwrap()[1..];
    assert_eq!(rounds.len(), 20, "ten calls, each followed by its result");
    for round in rounds.chunks(2) {
        let call = round[0]["content"].as_array().unwrap().last().unwrap();
        let result = &round[1]["content"][0];
        assert_eq!(call["type"], "tool_use");
        assert_eq!(result["tool_use_id"], call["id"]);
        assert!(result.to_string().contains("Next search:"), "{result}");
    }
    gateway.abort();
    provider.abort();
}
