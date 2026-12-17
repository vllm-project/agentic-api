//! The gateway-executed `computer` tool through the router: a continuation keeps the response's browser over the
//! WebSocket transport whether the turns are stored or kept only by the socket's session, and earlier turns'
//! screenshots reach the model as notes, or, kept as files, as the latest three images.
mod common;

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use url::Url;

use agentic_core::config::ComputerConfig;
use agentic_core::executor::ExecutionContext;
use agentic_core::test_support::fake_browser::FakeBrowser;
use common::{spawn_gateway, test_config, test_state};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn sse(events: &[Value]) -> String {
    let mut body = String::new();
    for event in events {
        write!(&mut body, "data: {event}\n\n").unwrap();
    }
    body.push_str("data: [DONE]\n\n");
    body
}

fn reply(stream: bool, item: &Value) -> Response {
    if !stream {
        return axum::Json(
            json!({"id": "resp_upstream", "object": "response", "model": "test-model",
            "status": "completed", "output": [item]}),
        )
        .into_response();
    }
    let mut added = item.clone();
    added["status"] = json!("in_progress");
    if item["type"] == "function_call" {
        added["arguments"] = json!("");
    } else {
        added["content"] = json!([]);
    }
    let body = sse(&[
        json!({"type": "response.created", "response": {"id": "resp_upstream", "status": "in_progress"}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": added}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        json!({"type": "response.completed", "response": {"id": "resp_upstream", "status": "completed",
            "output": [item]}}),
    ]);
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from(body))
        .unwrap()
}

/// A model that calls `computer` once after each user message, then answers.
async fn start_model() -> (String, Arc<Mutex<Vec<Value>>>, JoinHandle<()>) {
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&bodies);
    let app = Router::new().route(
        "/v1/responses",
        post(move |body: Bytes| {
            let bodies = Arc::clone(&recorded);
            async move {
                let body: Value = serde_json::from_slice(&body).unwrap();
                let input = body["input"].as_array().cloned().unwrap_or_default();
                let last_user = input.iter().rposition(|item| item["role"] == "user").unwrap_or(0);
                let answered = input[last_user..]
                    .iter()
                    .any(|item| item["type"] == "function_call_output")
                    || body["tools"].as_array().is_none_or(Vec::is_empty);
                let n = {
                    let mut bodies = bodies.lock().await;
                    bodies.push(body.clone());
                    bodies.len()
                };
                let item = if answered {
                    json!({"type": "message", "id": format!("msg_{n}"), "role": "assistant", "status": "completed",
                        "content": [{"type": "output_text", "text": "done", "annotations": []}]})
                } else {
                    json!({"type": "function_call", "id": format!("fc_{n}"), "call_id": format!("call_{n}"),
                        "name": "computer", "status": "completed",
                        "arguments": json!({"actions": [{"type": "wait"}]}).to_string()})
                };
                reply(body["stream"] == true, &item)
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, bodies, server)
}

async fn start_gateway(model_url: &str, browser: &FakeBrowser, files: &TempDir) -> (String, JoinHandle<()>) {
    let mut config = test_config(model_url);
    config.skip_llm_ready_check = true;
    config.tools.file_search.files_storage_dir = Some(files.path().to_path_buf());
    config.tools.computer = ComputerConfig::default()
        .with_endpoint(Some(Url::parse(browser.url()).unwrap()))
        .with_allowed_domains(vec!["example.com".to_owned()])
        .with_start_url(Some(Url::parse("https://example.com/").unwrap()));
    let mut state = test_state(&config).await;
    state.exec_ctx = Arc::new(ExecutionContext::from_config(&config).await.unwrap());
    spawn_gateway(state).await
}

/// Sends one `response.create` and returns the terminal response.
async fn turn(socket: &mut Socket, input: &str, store: bool, previous: Option<&Value>) -> Value {
    let mut body = json!({"type": "response.create", "model": "test-model", "input": input, "store": store,
        "tools": [{"type": "computer", "execution": "server"}]});
    if let Some(previous) = previous {
        body["previous_response_id"] = previous["id"].clone();
    }
    socket.send(Message::Text(body.to_string().into())).await.unwrap();
    loop {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await
            .expect("an event in time")
            .expect("the socket stays open")
            .unwrap();
        let Message::Text(text) = message else { continue };
        let event: Value = serde_json::from_str(&text).unwrap();
        match event["type"].as_str() {
            Some("response.completed" | "response.failed" | "response.incomplete") => return event["response"].clone(),
            Some("error") => panic!("the turn failed: {event}"),
            _ => {}
        }
    }
}

fn types(response: &Value) -> Vec<&str> {
    response["output"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["type"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_websocket_continuation_keeps_the_browser_stored_or_not() {
    for store in [true, false] {
        let (model_url, bodies, _model) = start_model().await;
        let browser = FakeBrowser::start().await;
        let files = TempDir::new().unwrap();
        let (gateway_url, _gateway) = start_gateway(&model_url, &browser, &files).await;
        let (mut socket, _) = connect_async(format!("{}/v1/responses", gateway_url.replacen("http", "ws", 1)))
            .await
            .unwrap();

        let mut previous: Option<Value> = None;
        for input in ["first", "second", "third"] {
            let response = turn(&mut socket, input, store, previous.as_ref()).await;
            assert_eq!(
                types(&response),
                ["computer_call", "computer_call_output", "message"],
                "store={store}: {response}"
            );
            previous = Some(response);
        }
        assert_eq!(
            browser.sessions(),
            1,
            "store={store}: every turn continues the first turn's browser"
        );
        let bodies = bodies.lock().await;
        assert_eq!(bodies.len(), 6, "store={store}");
        let last = bodies.last().unwrap().to_string();
        assert_eq!(
            last.matches("\"input_image\"").count(),
            1,
            "store={store}: only this turn's screenshot"
        );
        assert_eq!(
            last.matches("Screenshot not retained").count(),
            2,
            "store={store}: earlier ones are notes"
        );
    }
}

#[tokio::test]
async fn a_turn_without_the_computer_tool_is_sent_only_the_latest_screenshots_kept_as_files() {
    let (model_url, bodies, _model) = start_model().await;
    let browser = FakeBrowser::start().await;
    let files = TempDir::new().unwrap();
    let (gateway_url, _gateway) = start_gateway(&model_url, &browser, &files).await;
    let client = reqwest::Client::new();
    let create = |body: Value| {
        let request = client.post(format!("{gateway_url}/v1/responses")).json(&body);
        async move {
            let response = request.send().await.unwrap();
            assert!(response.status().is_success());
            response.json::<Value>().await.unwrap()
        }
    };

    let mut previous = Value::Null;
    for turn in 0..5 {
        let response = create(
            json!({"model": "test-model", "input": format!("turn {turn}"), "store": true,
            "previous_response_id": previous["id"],
            "tools": [{"type": "computer", "execution": "server", "screenshot": "file"}]}),
        )
        .await;
        assert_eq!(
            types(&response),
            ["computer_call", "computer_call_output", "message"],
            "{response}"
        );
        assert!(response["output"][1]["output"]["file_id"].is_string(), "{response}");
        previous = response;
    }
    let response = create(json!({"model": "test-model", "input": "how many?", "store": true,
        "previous_response_id": previous["id"], "tools": []}))
    .await;
    assert_eq!(types(&response), ["message"], "{response}");

    let last = bodies.lock().await.last().unwrap().to_string();
    assert_eq!(
        last.matches("\"input_image\"").count(),
        3,
        "the latest three files are fetched and sent"
    );
    assert_eq!(
        last.matches("Screenshot not retained").count(),
        2,
        "the two oldest are notes"
    );
}
