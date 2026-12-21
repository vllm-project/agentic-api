mod common;
#[path = "responses/model_capabilities.rs"]
mod model_capabilities;
#[path = "../../agentic-server-core/tests/support/multi_agent_contract.rs"]
pub mod multi_agent_contract;
#[path = "responses/multi_agent_stateless.rs"]
mod multi_agent_stateless;
#[path = "responses/prompt_cache_breakpoints.rs"]
mod prompt_cache_breakpoints;
#[path = "responses/prompt_cache_options.rs"]
mod prompt_cache_options;
#[path = "responses/sampling.rs"]
mod sampling;
#[path = "responses/stateless.rs"]
mod stateless;
#[path = "responses/stateless_cassettes.rs"]
mod stateless_cassettes;
#[path = "../../agentic-server-core/tests/support/mod.rs"]
mod support;

use axum::Router;
use axum::body::Bytes;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::post;
use http::StatusCode;
use std::collections::VecDeque;
use std::convert::Infallible;
use std::fmt::Write as _;
use std::future::Future;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, oneshot};
use tokio_util::sync::CancellationToken;

use agentic_core::executor::{ConversationHandler, ResponseHandler};
use agentic_core::proxy::ProxyState;
use agentic_core::storage::{ConversationStore, DbPool, ResponseMetadata, ResponseStore, create_pool_with_schema};
use agentic_core::test_support::TestContext;
use agentic_core::types::io::InOutItem;
use agentic_core::types::io::{InputItem, ResponsesInput};
use agentic_server::app::{AppState, DEFAULT_MAX_REQUEST_BODY_SIZE, WebSocketTracker};

use common::persist_turn;
use common::{
    spawn_forecast_mcp, spawn_gateway, spawn_mock_llm, test_config, test_state, test_state_with_max_request_body_size,
};

/// Deliberately tiny ceiling used to exercise the limit without large allocations.
const SMALL_REQUEST_SIZE_LIMIT: NonZeroUsize = NonZeroUsize::new(500).expect("nonzero");

const COMPETING_RESPONSE_ID: &str = "resp_competing";

enum MockResponse {
    GatedJson {
        body: String,
        arrived: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
    },
    GatedSse {
        first_chunk: String,
        terminal_chunk: String,
        arrived: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
    },
}

struct MockResponsesServer {
    url: String,
    handle: tokio::task::JoinHandle<()>,
}

struct GatedSse {
    first_chunk: Option<Bytes>,
    terminal_chunk: Option<Bytes>,
    release: oneshot::Receiver<()>,
}

impl futures::Stream for GatedSse {
    type Item = Result<Bytes, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(first_chunk) = self.first_chunk.take() {
            return Poll::Ready(Some(Ok(first_chunk)));
        }
        if self.terminal_chunk.is_none() {
            return Poll::Ready(None);
        }
        match Pin::new(&mut self.release).poll(cx) {
            Poll::Ready(_) => Poll::Ready(self.terminal_chunk.take().map(Ok)),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl MockResponsesServer {
    async fn start_gated_json(body: String) -> (Self, oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (arrived_tx, arrived_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let server = Self::start(MockResponse::GatedJson {
            body,
            arrived: arrived_tx,
            release: release_rx,
        })
        .await;
        (server, arrived_rx, release_tx)
    }

    async fn start_gated_sse(
        first_chunk: String,
        terminal_chunk: String,
    ) -> (Self, oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (arrived_tx, arrived_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let server = Self::start(MockResponse::GatedSse {
            first_chunk,
            terminal_chunk,
            arrived: arrived_tx,
            release: release_rx,
        })
        .await;
        (server, arrived_rx, release_tx)
    }

    async fn start(response: MockResponse) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let response = Arc::new(Mutex::new(Some(response)));
        let route_response = Arc::clone(&response);
        let app = Router::new().route(
            "/v1/responses",
            post(move || {
                let response = Arc::clone(&route_response);
                async move {
                    let response = response.lock().await.take().expect("mock response already consumed");
                    match response {
                        MockResponse::GatedJson { body, arrived, release } => {
                            let _ = arrived.send(());
                            let _ = release.await;
                            axum::response::Response::builder()
                                .status(StatusCode::OK)
                                .header(header::CONTENT_TYPE, "application/json")
                                .body(axum::body::Body::from(body))
                                .unwrap()
                                .into_response()
                        }
                        MockResponse::GatedSse {
                            first_chunk,
                            terminal_chunk,
                            arrived,
                            release,
                        } => {
                            let _ = arrived.send(());
                            axum::response::Response::builder()
                                .status(StatusCode::OK)
                                .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
                                .body(axum::body::Body::from_stream(GatedSse {
                                    first_chunk: Some(Bytes::from(first_chunk)),
                                    terminal_chunk: Some(Bytes::from(terminal_chunk)),
                                    release,
                                }))
                                .unwrap()
                                .into_response()
                        }
                    }
                }
            }),
        );
        let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            url: format!("http://{addr}"),
            handle,
        }
    }
}

impl Drop for MockResponsesServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

struct TestDb {
    path: PathBuf,
}

impl TestDb {
    fn new() -> Self {
        Self {
            path: std::env::temp_dir().join(format!("agentic_http_test_{}.db", uuid::Uuid::now_v7())),
        }
    }

    fn url(&self) -> String {
        format!("sqlite://{}", self.path.display())
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(self.path.with_extension("db-shm"));
        let _ = std::fs::remove_file(self.path.with_extension("db-wal"));
    }
}

struct StorageBackedState {
    state: AppState,
    pool: Arc<DbPool>,
    _db: TestDb,
}

async fn storage_backed_state(llm_url: &str) -> StorageBackedState {
    let db = TestDb::new();
    let pool = create_pool_with_schema(Some(&db.url())).await.unwrap();
    let mut config = test_config(llm_url);
    // These functional tests exercise conversation routes without a bearer
    // token, so leave the key unset (the documented unauthenticated mode).
    config.openai_api_key = None;
    let client = Arc::new(reqwest::Client::new());
    let exec_ctx = Arc::new(
        TestContext::new(config.llm_api_base.clone())
            .handlers(
                ConversationHandler::new(ConversationStore::new(Arc::clone(&pool))),
                ResponseHandler::new(ResponseStore::new(Arc::clone(&pool))),
            )
            .client(client)
            .build()
            .await,
    );
    let proxy_state = ProxyState::new(config.clone()).expect("proxy state");
    let state = AppState {
        proxy_state,
        exec_ctx,
        llm_readiness_client: agentic_core::readiness::llm_readiness_client().expect("readiness client"),
        direct_status: None,
        readiness_tracker: agentic_server::app::ReadinessTracker::default(),
        shutdown_token: CancellationToken::new(),
        websocket_tracker: WebSocketTracker::default(),
        max_request_body_size: DEFAULT_MAX_REQUEST_BODY_SIZE,
    };
    StorageBackedState { state, pool, _db: db }
}

async fn create_conversation(client: &reqwest::Client, gateway_url: &str) -> String {
    let response = client
        .post(format!("{gateway_url}/v1/conversations"))
        .json(&serde_json::json!({"store": true}))
        .send()
        .await
        .expect("conversation request");
    assert_eq!(response.status(), StatusCode::OK);
    response
        .json::<serde_json::Value>()
        .await
        .expect("conversation response JSON")["id"]
        .as_str()
        .expect("conversation ID")
        .to_owned()
}

fn competing_turn_items() -> Vec<InOutItem> {
    Vec::<InputItem>::from(&ResponsesInput::Text("competing turn".to_owned()))
        .into_iter()
        .map(InOutItem::Input)
        .collect()
}

async fn persist_competing_turn(pool: &Arc<DbPool>, conversation_id: &str) {
    persist_turn(
        &ConversationStore::new(Arc::clone(pool)),
        "default_tenant",
        conversation_id,
        COMPETING_RESPONSE_ID,
        competing_turn_items(),
        &ResponseMetadata {
            multi_agent_tree: None,
            model: "competing-model".to_owned(),
            ..ResponseMetadata::default()
        },
    )
    .await
    .expect("competing turn should persist");
}

fn sse_events(body: &str) -> Vec<serde_json::Value> {
    body.split("\n\n")
        .filter(|frame| !frame.is_empty() && *frame != "data: [DONE]")
        .map(|frame| {
            let (event_line, data_line) = frame.split_once('\n').expect("named SSE event and data lines");
            let event_name = event_line.strip_prefix("event: ").expect("SSE event header");
            let data = data_line.strip_prefix("data: ").expect("SSE data");
            let event: serde_json::Value = serde_json::from_str(data).expect("SSE data should be JSON");
            assert_eq!(event["type"].as_str(), Some(event_name));
            event
        })
        .collect()
}

fn gated_sse_chunks() -> (String, String) {
    let created = serde_json::json!({
        "type": "response.created",
        "sequence_number": 0,
        "response": {"id": "resp_upstream_stale_sse", "status": "in_progress"}
    });
    let added = serde_json::json!({
        "type": "response.output_item.added",
        "sequence_number": 1,
        "output_index": 0,
        "item": {"id": "msg_upstream_stale_sse", "type": "message"}
    });
    let delta = serde_json::json!({
        "type": "response.output_text.delta",
        "sequence_number": 2,
        "item_id": "msg_upstream_stale_sse",
        "output_index": 0,
        "content_index": 0,
        "delta": "partial"
    });
    let completed = serde_json::json!({
        "type": "response.completed",
        "sequence_number": 3,
        "response": {"id": "resp_upstream_stale_sse", "status": "completed", "usage": null}
    });
    (
        format!("data: {created}\n\ndata: {added}\n\ndata: {delta}\n\n"),
        format!("data: {completed}\n\ndata: [DONE]\n\n"),
    )
}

/// A turn that ran while a competing turn was stored is appended after it, as `OpenAI` does.
async fn assert_turn_appended_after_competing_turn(pool: &Arc<DbPool>, conversation_id: &str, response_id: &str) {
    let items = ConversationStore::new(Arc::clone(pool))
        .rehydrate("default_tenant", conversation_id)
        .await
        .expect("conversation history")
        .items;
    let competing = competing_turn_items();
    assert_eq!(items[..competing.len()], competing[..]);
    assert!(
        items.len() > competing.len(),
        "the later turn's items follow the competing turn"
    );
    let response = ResponseStore::new(Arc::clone(pool))
        .get("default_tenant", response_id)
        .await
        .expect("the later turn is stored");
    assert_eq!(response.conversation_id.as_deref(), Some(conversation_id));
}

async fn assert_response_not_persisted(pool: &Arc<DbPool>, response_id: &str) {
    let error = ResponseStore::new(Arc::clone(pool))
        .get("default_tenant", response_id)
        .await
        .expect_err("rejected response must not be persisted");
    assert!(error.is_not_found(), "expected missing response, got {error}");
}

/// Spawn a mock vLLM that returns a minimal valid JSON response.
async fn spawn_mock_vllm_json() -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new().route(
        "/v1/responses",
        post(|| async {
            axum::response::Response::builder()
                .status(200)
                .header("Content-Type", "application/json")
                .body(axum::body::Body::from(
                    r#"{"id":"mock_id","object":"response","status":"completed",
                        "model":"test","output":[],"created_at":0}"#,
                ))
                .unwrap()
                .into_response()
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), handle)
}

async fn spawn_mock_vllm_json_capture() -> (String, Arc<Mutex<Vec<serde_json::Value>>>, tokio::task::JoinHandle<()>) {
    spawn_mock_vllm_json_capture_body(serde_json::json!({
        "id": "mock_id",
        "object": "response",
        "status": "completed",
        "model": "test",
        "output": [],
        "created_at": 0
    }))
    .await
}

async fn spawn_mock_vllm_json_capture_body(
    response_body: serde_json::Value,
) -> (String, Arc<Mutex<Vec<serde_json::Value>>>, tokio::task::JoinHandle<()>) {
    spawn_mock_vllm_json_capture_sequence(vec![response_body]).await
}

async fn spawn_mock_vllm_json_capture_sequence(
    response_bodies: Vec<serde_json::Value>,
) -> (String, Arc<Mutex<Vec<serde_json::Value>>>, tokio::task::JoinHandle<()>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let route_requests = Arc::clone(&requests);
    let response_body = Arc::new(Mutex::new(std::collections::VecDeque::from(response_bodies)));
    let app = Router::new().route(
        "/v1/responses",
        post(move |body: Bytes| {
            let route_requests = Arc::clone(&route_requests);
            let response_body = Arc::clone(&response_body);
            async move {
                let body = serde_json::from_slice::<serde_json::Value>(&body).unwrap();
                route_requests.lock().await.push(body);
                let mut responses = response_body.lock().await;
                let response = if responses.len() > 1 {
                    responses.pop_front().unwrap()
                } else {
                    responses.front().unwrap().clone()
                };
                axum::response::Response::builder()
                    .status(200)
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(response.to_string()))
                    .unwrap()
                    .into_response()
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), requests, handle)
}

async fn spawn_mock_vllm_json_capture_bytes() -> (String, Arc<Mutex<Vec<Bytes>>>, tokio::task::JoinHandle<()>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let route_requests = Arc::clone(&requests);
    let app = Router::new().route(
        "/v1/responses",
        post(move |body: Bytes| {
            let route_requests = Arc::clone(&route_requests);
            async move {
                route_requests.lock().await.push(body);
                axum::response::Response::builder()
                    .status(200)
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(
                        r#"{"id":"mock_id","object":"response","status":"completed",
                            "model":"test","output":[],"created_at":0}"#,
                    ))
                    .unwrap()
                    .into_response()
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), requests, handle)
}

async fn spawn_tool_search_sse_sequence(
    responses: Vec<String>,
) -> (String, Arc<Mutex<Vec<serde_json::Value>>>, tokio::task::JoinHandle<()>) {
    let responses = Arc::new(Mutex::new(VecDeque::from(responses)));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let route_responses = Arc::clone(&responses);
    let route_requests = Arc::clone(&requests);
    let app = Router::new().route(
        "/v1/responses",
        post(move |body: Bytes| {
            let route_responses = Arc::clone(&route_responses);
            let route_requests = Arc::clone(&route_requests);
            async move {
                route_requests
                    .lock()
                    .await
                    .push(serde_json::from_slice(&body).expect("request JSON"));
                let response = route_responses.lock().await.pop_front().expect("prepared SSE response");
                axum::response::Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
                    .body(axum::body::Body::from(response))
                    .unwrap()
                    .into_response()
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), requests, handle)
}

fn tool_search_sse() -> String {
    let events = [
        serde_json::json!({
            "type":"response.created",
            "response":{
                "id":"up_search","status":"in_progress",
                "tools":[{"type":"function","name":"tool_search","parameters":{"type":"object"}}]
            }
        }),
        serde_json::json!({
            "type":"response.output_item.added","output_index":0,
            "item":{"id":"fc_search","type":"function_call","status":"in_progress",
                "name":"tool_search","call_id":"call_search","arguments":""}
        }),
        serde_json::json!({
            "type":"response.function_call_arguments.delta","output_index":0,
            "item_id":"fc_search","delta":"{\"query\":\"weather\"}"
        }),
        serde_json::json!({
            "type":"response.function_call_arguments.done","output_index":0,
            "item_id":"fc_search","name":"tool_search","arguments":"{\"query\":\"weather\"}"
        }),
        serde_json::json!({
            "type":"response.output_item.done","output_index":0,
            "item":{"id":"fc_search","type":"function_call","status":"completed",
                "name":"tool_search","call_id":"call_search","arguments":"{\"query\":\"weather\"}"}
        }),
        serde_json::json!({"type":"response.completed","response":{"id":"up_search","status":"completed","usage":null}}),
    ];
    encode_sse_events(events)
}

fn encode_sse_events(events: impl IntoIterator<Item = serde_json::Value>) -> String {
    let mut response = String::new();
    for event in events {
        writeln!(&mut response, "data: {event}\n").expect("writing to String cannot fail");
    }
    response.push_str("data: [DONE]\n\n");
    response
}

fn function_call_sse(name: &str, item_id: &str, call_id: &str, arguments: &str) -> String {
    let events = [
        serde_json::json!({
            "type":"response.created",
            "response":{
                "id":"up_call","status":"in_progress",
                "tools":[{"type":"function","name":name,"parameters":{"type":"object"}}]
            }
        }),
        serde_json::json!({
            "type":"response.output_item.added","output_index":0,
            "item":{"id":item_id,"type":"function_call","status":"in_progress",
                "name":name,"call_id":call_id,"arguments":""}
        }),
        serde_json::json!({
            "type":"response.output_item.done","output_index":0,
            "item":{"id":item_id,"type":"function_call","status":"completed",
                "name":name,"call_id":call_id,"arguments":arguments}
        }),
        serde_json::json!({"type":"response.completed","response":{"id":"up_call","status":"completed","usage":null}}),
    ];
    encode_sse_events(events)
}

fn final_message_sse() -> String {
    let events = [
        serde_json::json!({"type":"response.created","response":{"id":"up_final","status":"in_progress"}}),
        serde_json::json!({
            "type":"response.output_item.added","output_index":0,
            "item":{"id":"msg_final","type":"message","role":"assistant","status":"in_progress","content":[]}
        }),
        serde_json::json!({
            "type":"response.output_text.delta","output_index":0,"content_index":0,
            "item_id":"msg_final","delta":"PARIS_WEATHER_OK"
        }),
        serde_json::json!({"type":"response.completed","response":{"id":"up_final","status":"completed","usage":null}}),
    ];
    encode_sse_events(events)
}

fn assert_public_search_sse(
    first_events: &[serde_json::Value],
    deferred_weather: &serde_json::Value,
) -> serde_json::Value {
    let public_tools = serde_json::json!([
        {
            "type":"tool_search","execution":"client","description":"Search tools",
            "parameters":{"type":"object","properties":{"query":{"type":"string"}}}
        },
        deferred_weather
    ]);
    let response_tool_envelopes = first_events
        .iter()
        .filter_map(|event| event.get("response"))
        .filter_map(|response| response.get("tools"))
        .collect::<Vec<_>>();
    assert!(!response_tool_envelopes.is_empty());
    assert!(response_tool_envelopes.iter().all(|tools| *tools == &public_tools));
    assert!(first_events.iter().all(|event| {
        event["response"]["tools"].as_array().is_none_or(|tools| {
            tools
                .iter()
                .all(|tool| !(tool["type"] == "function" && tool["name"] == "tool_search"))
        })
    }));
    assert_eq!(
        first_events
            .iter()
            .map(|event| event["sequence_number"].as_u64())
            .collect::<Vec<_>>(),
        (0..u64::try_from(first_events.len()).unwrap())
            .map(Some)
            .collect::<Vec<_>>()
    );
    assert!(first_events.iter().all(|event| {
        !matches!(
            event["type"].as_str(),
            Some("response.function_call_arguments.delta" | "response.function_call_arguments.done" | "error")
        )
    }));
    let search_lifecycle = first_events
        .iter()
        .filter(|event| {
            matches!(
                event["type"].as_str(),
                Some("response.output_item.added" | "response.output_item.done")
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(search_lifecycle.len(), 2);
    assert_eq!(search_lifecycle[0]["item"]["type"], "tool_search_call");
    assert_eq!(search_lifecycle[0]["item"]["status"], "in_progress");
    assert_eq!(search_lifecycle[0]["item"]["arguments"], serde_json::json!({}));
    assert_eq!(search_lifecycle[1]["item"]["type"], "tool_search_call");
    assert_eq!(search_lifecycle[1]["item"]["status"], "completed");
    assert_eq!(
        search_lifecycle[1]["item"]["arguments"],
        serde_json::json!({"query":"weather"})
    );
    assert_eq!(search_lifecycle[0]["item"]["id"], search_lifecycle[1]["item"]["id"]);
    assert_eq!(
        search_lifecycle[0]["item"]["call_id"],
        search_lifecycle[1]["item"]["call_id"]
    );
    assert_eq!(search_lifecycle[0]["output_index"], search_lifecycle[1]["output_index"]);
    let search_call = first_events.last().expect("first terminal")["response"]["output"][0].clone();
    assert_eq!(search_call["type"], "tool_search_call");
    assert_eq!(search_call["id"], "tsc_search");
    assert_eq!(search_call, search_lifecycle[1]["item"]);
    search_call
}

#[tokio::test]
async fn test_http_sse_tool_search_three_request_continuation_stays_public() {
    let (llm_url, requests, _llm) = spawn_tool_search_sse_sequence(vec![
        tool_search_sse(),
        function_call_sse("get_weather", "fc_weather", "call_weather", "{\"city\":\"Paris\"}"),
        final_message_sse(),
    ])
    .await;
    let (gateway_url, _gateway) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;
    let client = reqwest::Client::new();
    let deferred_weather = serde_json::json!({
        "type":"function","name":"get_weather","description":"Get weather",
        "parameters":{"type":"object","properties":{"city":{"type":"string"}}},
        "defer_loading":true
    });
    let first_response = client
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model":"test","input":"find weather","store":false,"stream":true,"parallel_tool_calls":false,
            "tools":[
                {"type":"tool_search","execution":"client","description":"Search tools",
                    "parameters":{"type":"object","properties":{"query":{"type":"string"}}}},
                deferred_weather.clone()
            ]
        }))
        .send()
        .await
        .expect("first response");
    assert_eq!(first_response.status(), StatusCode::OK);
    let first_body = first_response.text().await.expect("first SSE body");
    let first_events = sse_events(&first_body);
    let search_call = assert_public_search_sse(&first_events, &deferred_weather);

    let search_output = serde_json::json!({
        "type":"tool_search_output","call_id":"call_search","tools":[deferred_weather]
    });
    let second_response = client
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model":"test","input":[search_call.clone(),search_output.clone()],"store":false,"stream":true
        }))
        .send()
        .await
        .expect("second response");
    let second_body = second_response.text().await.expect("second SSE body");
    let second_events = sse_events(&second_body);
    let weather_call = second_events.last().unwrap()["response"]["output"][0].clone();
    assert_eq!(weather_call["type"], "function_call");
    assert_eq!(weather_call["name"], "get_weather");

    let third_response = client
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model":"test",
            "input":[
                search_call,search_output,weather_call,
                {"type":"function_call_output","call_id":"call_weather","output":"sunny"}
            ],
            "store":false,"stream":true
        }))
        .send()
        .await
        .expect("third response");
    let third_events = sse_events(&third_response.text().await.expect("third SSE body"));
    assert_eq!(
        third_events.last().unwrap()["response"]["output"][0]["content"][0]["text"],
        "PARIS_WEATHER_OK"
    );

    let requests = requests.lock().await;
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0]["tools"].as_array().map(Vec::len), Some(1));
    assert_eq!(requests[0]["tools"][0]["name"], "tool_search");
    assert!(
        requests[1]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "get_weather")
    );
    assert!(requests[1]["input"].as_array().unwrap().iter().any(|item| {
        item["type"] == "function_call" && item["name"] == "tool_search" && item["call_id"] == "call_search"
    }));
    assert!(
        requests[2]["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| { item["type"] == "function_call_output" && item["call_id"] == "call_weather" })
    );
}

#[tokio::test]
async fn test_store_false_executes_json_without_storage() {
    // Arrange
    let (llm_url, _h1) = spawn_mock_vllm_json().await;
    let (gw_url, _h2) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;

    // Act
    let resp = reqwest::Client::new()
        .post(format!("{gw_url}/v1/responses"))
        .json(&serde_json::json!({"model":"test","input":[{"type":"message","role":"user","content":"hi"}],"store":false,"stream":false}))
        .send()
        .await
        .unwrap();

    // The gateway assembles the response even when storage is disabled.
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body["id"].as_str().unwrap().starts_with("resp_"));
    assert_eq!(body["store"], false);
}

#[cfg(not(feature = "embedded-code-interpreter"))]
#[tokio::test]
async fn code_interpreter_disabled_rejects_before_http_upstream_inference() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture().await;
    let (gateway_url, _gateway) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": "test input",
            "store": false,
            "tools": [{"type": "code_interpreter", "container": {"type": "auto"}}]
        }))
        .send()
        .await
        .expect("gateway response");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response.json().await.expect("error response JSON");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("code_interpreter is disabled"))
    );
    assert!(
        requests.lock().await.is_empty(),
        "the upstream mock must receive no requests"
    );
}

/// A declaration's own MCP checks run with request validation, so a streaming request gets the error before its
/// stream starts, as a JSON request does.
#[tokio::test]
async fn unsupported_mcp_options_reject_before_the_stream() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture().await;
    let (gateway_url, _gateway) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;

    for (server, streams, message) in [
        (
            serde_json::json!({"type": "mcp", "server_label": "docs", "connector_id": "connector_dropbox"}),
            &[false, true][..],
            "MCP connector_id is not supported; configure server_url instead",
        ),
        (
            serde_json::json!({"type": "mcp", "server_label": "docs", "server_url": "https://docs.example/mcp",
                "require_approval": "always"}),
            &[true][..],
            "MCP require_approval 'always' is not supported with stream or multi_agent",
        ),
    ] {
        for &stream in streams {
            let response = reqwest::Client::new()
                .post(format!("{gateway_url}/v1/responses"))
                .json(&serde_json::json!({
                    "model": "test", "input": "test input", "store": false, "stream": stream, "tools": [server]
                }))
                .send()
                .await
                .expect("gateway response");

            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "stream {stream}: {message}");
            let body: serde_json::Value = response.json().await.expect("error response JSON");
            assert_eq!(body["error"]["type"], "invalid_request_error");
            assert!(
                body["error"]["message"]
                    .as_str()
                    .is_some_and(|text| text.contains(message)),
                "{body}"
            );
        }
    }
    assert!(
        requests.lock().await.is_empty(),
        "the upstream mock must receive no requests"
    );
}

#[tokio::test]
async fn lone_client_code_interpreter_function_reaches_upstream() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture().await;
    let (gateway_url, _gateway) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": "test input",
            "store": false,
            "tools": [{"type": "function", "name": "code_interpreter"}]
        }))
        .send()
        .await
        .expect("gateway response");

    assert_eq!(response.status(), StatusCode::OK);
    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["tools"][0]["type"], "function");
    assert_eq!(requests[0]["tools"][0]["name"], "code_interpreter");
}

#[tokio::test]
async fn code_interpreter_name_collision_fails_before_inference() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture().await;
    let (gateway_url, _gateway) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": "test input",
            "store": false,
            "tools": [
                {"type": "function", "name": "code_interpreter"},
                {"type": "code_interpreter", "container": {"type": "auto"}}
            ]
        }))
        .send()
        .await
        .expect("gateway response");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response.json().await.expect("error response JSON");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("fixed model-visible tool name 'code_interpreter'"))
    );
    assert!(
        requests.lock().await.is_empty(),
        "a fixed-name collision must not contact upstream inference"
    );
}

/// Regression test for vllm-project/agentic-api#150: a structured message
/// input item omitting the `"type": "message"` discriminant must still be
/// accepted by the endpoint, not rejected as an untagged-enum mismatch.
#[tokio::test]
async fn test_structured_input_without_message_type_is_accepted() {
    // Arrange
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture().await;
    let (gw_url, _gateway) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;

    // Act — the exact payload reported in #150: a message item with structured
    // `content` parts but no top-level `"type"` field.
    let resp = reqwest::Client::new()
        .post(format!("{gw_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "dummy",
            "input": [
                {
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "hi new"}
                    ]
                }
            ],
            "store": false,
            "stream": false
        }))
        .send()
        .await
        .unwrap();

    // Assert — the gateway parses the shorthand message and forwards it upstream.
    assert_eq!(resp.status(), 200);
    let forwarded = requests.lock().await;
    assert_eq!(forwarded.len(), 1);
    assert_eq!(forwarded[0]["input"][0]["role"], "user");
    assert_eq!(forwarded[0]["input"][0]["content"][0]["type"], "input_text");
    assert_eq!(forwarded[0]["input"][0]["content"][0]["text"], "hi new");
}

#[tokio::test]
async fn test_store_false_manual_tool_search_replay_loads_returned_function() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture_body(serde_json::json!({
        "id": "upstream_loaded_call",
        "object": "response",
        "status": "completed",
        "model": "test",
        "created_at": 0,
        "output": [{
            "type": "function_call",
            "id": "fc_weather_1",
            "call_id": "call_weather_1",
            "name": "get_weather",
            "arguments": "{\"city\":\"Paris\"}",
            "status": "completed"
        }]
    }))
    .await;
    let (gateway_url, _gateway) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": [
                {
                    "type": "tool_search_call",
                    "id": "tsc_1",
                    "call_id": "call_search_1",
                    "arguments": {"query": "weather"}
                },
                {
                    "type": "tool_search_output",
                    "call_id": "call_search_1",
                    "tools": [{
                        "type": "function",
                        "name": "get_weather",
                        "description": "Get weather",
                        "parameters": {
                            "type": "object",
                            "properties": {"city": {"type": "string"}},
                            "required": ["city"]
                        },
                        "defer_loading": true
                    }]
                }
            ],
            "tools": [],
            "store": false,
            "stream": false
        }))
        .send()
        .await
        .expect("gateway response");

    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await.expect("response JSON");
    assert_eq!(body["output"][0]["type"], "function_call");
    assert_eq!(body["output"][0]["name"], "get_weather");

    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert!(requests[0].get("previous_response_id").is_none());
    assert_eq!(requests[0]["input"][0]["type"], "function_call");
    assert_eq!(requests[0]["input"][0]["name"], "tool_search");
    assert_eq!(requests[0]["input"][0]["call_id"], "call_search_1");
    assert_eq!(requests[0]["input"][1]["type"], "function_call_output");
    assert_eq!(requests[0]["input"][1]["call_id"], "call_search_1");
    assert_eq!(requests[0]["tools"].as_array().map(Vec::len), Some(1));
    assert_eq!(requests[0]["tools"][0]["name"], "get_weather");
    assert!(requests[0]["tools"][0].get("defer_loading").is_none());
}

#[tokio::test]
async fn test_store_false_fresh_tool_search_lowers_and_translates_blocking_call() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture_body(serde_json::json!({
        "id": "upstream_search_call",
        "object": "response",
        "status": "completed",
        "model": "test",
        "created_at": 0,
        "output": [{
            "type": "function_call",
            "id": "fc_search_1",
            "call_id": "call_search_1",
            "name": "tool_search",
            "arguments": "{\"query\":\"weather\"}",
            "status": "completed"
        }]
    }))
    .await;
    let (gateway_url, _gateway) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": "find a weather tool",
            "tools": [
                {
                    "type": "tool_search",
                    "execution": "client",
                    "description": "Search the client catalog",
                    "parameters": {
                        "type": "object",
                        "properties": {"query": {"type": "string"}},
                        "required": ["query"]
                    }
                },
                {
                    "type": "function",
                    "name": "get_weather",
                    "description": "Get weather",
                    "parameters": {"type": "object"},
                    "defer_loading": true
                }
            ],
            "store": false,
            "stream": false
        }))
        .send()
        .await
        .expect("gateway response");

    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await.expect("response JSON");
    assert_eq!(
        body["output"][0],
        serde_json::json!({
            "type": "tool_search_call",
            "id": "tsc_search_1",
            "call_id": "call_search_1",
            "execution": "client",
            "arguments": {"query": "weather"},
            "status": "completed"
        })
    );

    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["tools"].as_array().map(Vec::len), Some(1));
    assert_eq!(requests[0]["tools"][0]["type"], "function");
    assert_eq!(requests[0]["tools"][0]["name"], "tool_search");
    assert!(
        requests[0]["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().all(|tool| tool["name"] != "get_weather")),
        "deferred function schema must not be a top-level private tool"
    );
    assert!(
        requests[0]["tools"][0]["description"]
            .as_str()
            .is_some_and(|description| description.contains("get_weather")),
        "safe synthetic catalog keeps function identity"
    );
}

#[tokio::test]
async fn test_blocking_tool_search_rejects_invalid_upstream_arguments_as_bad_gateway() {
    let (llm_url, _requests, _llm) = spawn_mock_vllm_json_capture_body(serde_json::json!({
        "id": "upstream_bad_search_call",
        "object": "response",
        "status": "completed",
        "model": "test",
        "created_at": 0,
        "output": [{
            "type": "function_call",
            "id": "fc_search_bad",
            "call_id": "call_search_bad",
            "name": "tool_search",
            "arguments": "not valid JSON",
            "status": "completed"
        }]
    }))
    .await;
    let (gateway_url, _gateway) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": "find a tool",
            "tools": [{
                "type": "tool_search",
                "execution": "client",
                "description": "Search",
                "parameters": {"type": "object"}
            }],
            "store": false,
            "stream": false
        }))
        .send()
        .await
        .expect("gateway response");

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body: serde_json::Value = response.json().await.expect("error JSON");
    assert_eq!(body["error"]["type"], "tool_error");
}

#[tokio::test]
async fn test_store_false_rejects_unknown_text_format_before_upstream() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture_bytes().await;
    let (gateway_url, _gateway) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;
    let request_body = r#"{"model":"test","input":"hi","store":false,"stream":false,"text":{"format":{"type":"provider_format","provider_option":true}}}"#;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .header("Content-Type", "application/json")
        .body(request_body)
        .send()
        .await
        .expect("stateless response request");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(requests.lock().await.is_empty());
}

#[tokio::test]
async fn test_duplicate_routing_field_is_rejected_before_upstream() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture_bytes().await;
    let (gateway_url, _gateway) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;
    let request_body = r#"{"model":"test","input":"hi","store":true,"store":false}"#;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .header("Content-Type", "application/json")
        .body(request_body)
        .send()
        .await
        .expect("response request with a duplicate routing field");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        requests.lock().await.is_empty(),
        "invalid request must not reach upstream"
    );
}

#[tokio::test]
async fn test_invalid_json_is_rejected_before_upstream() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture_bytes().await;
    let (gateway_url, _gateway) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .header("Content-Type", "application/json")
        .body(r#"{"model":"test","store":false"#)
        .send()
        .await
        .expect("syntactically invalid response request");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        requests.lock().await.is_empty(),
        "invalid request must not reach upstream"
    );
}

#[tokio::test]
async fn test_unsupported_input_item_is_rejected_before_upstream() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture_bytes().await;
    let (gateway_url, _gateway) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;
    let client = reqwest::Client::new();

    for store in [false, true] {
        for stream in [false, true] {
            let response = client
                .post(format!("{gateway_url}/v1/responses"))
                .json(&serde_json::json!({
                    "model": "test",
                    "store": store,
                    "stream": stream,
                    "input": [
                        {"role": "user", "content": "hi"},
                        {"type": "local_shell_call", "id": "lsh_1", "call_id": "call_1", "action": {"type": "exec"}}
                    ]
                }))
                .send()
                .await
                .expect("unsupported input request");

            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body: serde_json::Value = response.json().await.expect("error envelope");
            assert_eq!(body["error"]["code"], "invalid_request_error");
            assert_eq!(body["error"]["type"], "invalid_request_error");
            assert!(body["error"].get("param").is_none(), "request shape, not a parameter");
            let message = body["error"]["message"].as_str().expect("error message");
            assert!(!message.is_empty(), "the boundary reports why the body was rejected");
        }
    }
    assert!(requests.lock().await.is_empty(), "rejected before reaching upstream");
}

#[tokio::test]
async fn test_store_false_with_web_search_reaches_executor() {
    // Arrange
    let (llm_url, requests, _h1) = spawn_mock_vllm_json_capture().await;
    let (gw_url, _h2) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;

    // Act
    let resp = reqwest::Client::new()
        .post(format!("{gw_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": [{"type": "message", "role": "user", "content": "hi"}],
            "tools": [{"type": "web_search_preview"}],
            "store": false,
            "stream": false
        }))
        .send()
        .await
        .unwrap();

    // Assert — gateway tools need executor normalization even when persistence is disabled.
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body["id"].as_str().unwrap_or("").starts_with("resp_"));
    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["tools"][0]["type"], "function");
    assert_eq!(requests[0]["tools"][0]["name"], "web_search");
}

#[tokio::test]
async fn test_stateful_request_forwards_reasoning_configuration() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let reasoning = serde_json::json!({
        "context": "all_turns",
        "effort": "high",
        "generate_summary": "concise",
        "mode": "pro",
        "summary": "detailed"
    });

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": "hi",
            "reasoning": reasoning,
            "store": true,
            "stream": false
        }))
        .send()
        .await
        .expect("stateful response request");

    assert_eq!(response.status(), StatusCode::OK);
    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["reasoning"], reasoning);
}

#[tokio::test]
async fn test_prompt_cache_key_matches_stateless_and_stored_execution() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();
    let mut stored_response_id = None;

    for store in [false, true] {
        let response = client
            .post(format!("{gateway_url}/v1/responses"))
            .json(&serde_json::json!({
                "model": "test",
                "input": "hi",
                "prompt_cache_key": "workspace-a",
                "store": store,
                "stream": false
            }))
            .send()
            .await
            .expect("response request");
        assert_eq!(response.status(), StatusCode::OK);
        if store {
            let body: serde_json::Value = response.json().await.expect("typed response body");
            stored_response_id = Some(body["id"].as_str().expect("stored response id").to_owned());
        }
    }

    let stored_response_id = stored_response_id.expect("stateful request should return an id");
    let continuation = client
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": "continue",
            "previous_response_id": stored_response_id,
            "store": true,
            "stream": false
        }))
        .send()
        .await
        .expect("continuation request");
    assert_eq!(continuation.status(), StatusCode::OK);

    let requests = requests.lock().await;
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0]["prompt_cache_key"], "workspace-a");
    assert_eq!(requests[1]["prompt_cache_key"], "workspace-a");
    assert!(requests[2].get("prompt_cache_key").is_none());
}

#[tokio::test]
async fn test_safety_identifier_is_forwarded_and_echoed_on_the_response() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": "hi",
            "safety_identifier": "end-user-1234",
            "store": false,
            "stream": false
        }))
        .send()
        .await
        .expect("response request");
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await.expect("typed response body");
    assert_eq!(body["safety_identifier"], "end-user-1234");

    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["safety_identifier"], "end-user-1234");
}

#[tokio::test]
async fn test_service_tier_matches_stateless_and_stored_execution() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture_body(serde_json::json!({
        "id": "mock_id",
        "object": "response",
        "status": "completed",
        "model": "test",
        "output": [],
        "created_at": 0,
        "service_tier": "default"
    }))
    .await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();
    let mut stored_response_id = None;

    for store in [false, true] {
        let response = client
            .post(format!("{gateway_url}/v1/responses"))
            .json(&serde_json::json!({
                "model": "test",
                "input": "hi",
                "service_tier": "priority",
                "store": store,
                "stream": false
            }))
            .send()
            .await
            .expect("response request");
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = response.json().await.expect("response body");
        assert_eq!(body["service_tier"], "default");
        if store {
            stored_response_id = Some(body["id"].as_str().expect("stored response id").to_owned());
        }
    }

    let stored_response_id = stored_response_id.expect("stateful request should return an id");
    let retrieved: serde_json::Value = client
        .get(format!("{gateway_url}/v1/responses/{stored_response_id}"))
        .bearer_auth("test-key")
        .send()
        .await
        .expect("retrieve stored response")
        .json()
        .await
        .expect("retrieved response body");
    assert_eq!(retrieved["service_tier"], "default");

    let continuation = client
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": "continue",
            "previous_response_id": stored_response_id,
            "store": true,
            "stream": false
        }))
        .send()
        .await
        .expect("continuation request");
    assert_eq!(continuation.status(), StatusCode::OK);

    let requests = requests.lock().await;
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0]["service_tier"], "priority");
    assert_eq!(requests[1]["service_tier"], "priority");
    assert!(requests[2].get("service_tier").is_none());
}

#[tokio::test]
async fn test_prompt_cache_key_matches_stateless_and_stored_sse_execution() {
    let (llm_url, requests, llm) = spawn_tool_search_sse_sequence(vec![final_message_sse(); 2]).await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, gateway) = spawn_gateway(fixture.state.clone()).await;
    for store in [false, true] {
        let response = reqwest::Client::new()
            .post(format!("{gateway_url}/v1/responses"))
            .json(&serde_json::json!({
                "model": "test", "input": "hi", "prompt_cache_key": "workspace-a",
                "store": store, "stream": true
            }))
            .send()
            .await
            .expect("streaming response");
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response.headers()[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/event-stream")
        );
        let body = response.text().await.expect("complete SSE body");
        let events: Vec<serde_json::Value> = body
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .filter(|data| *data != "[DONE]")
            .map(|data| serde_json::from_str(data).expect("SSE JSON event"))
            .collect();
        assert_eq!(events.last().expect("terminal event")["type"], "response.completed");
    }
    let requests = requests.lock().await;
    assert_eq!(requests.len(), 2);
    for request in requests.iter() {
        assert_eq!(request["prompt_cache_key"], "workspace-a");
        assert_eq!(request["stream"], true);
    }
    gateway.abort();
    llm.abort();
}

#[tokio::test]
async fn test_service_tier_matches_stateless_and_stored_sse_execution() {
    let response = final_message_sse().replace(
        "\"status\":\"completed\",\"usage\":null",
        "\"status\":\"completed\",\"service_tier\":\"default\",\"usage\":null",
    );
    let (llm_url, requests, llm) = spawn_tool_search_sse_sequence(vec![response.clone(), response]).await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, gateway) = spawn_gateway(fixture.state.clone()).await;

    for store in [false, true] {
        let response = reqwest::Client::new()
            .post(format!("{gateway_url}/v1/responses"))
            .json(&serde_json::json!({
                "model": "test", "input": "hi", "service_tier": "priority",
                "store": store, "stream": true
            }))
            .send()
            .await
            .expect("streaming response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.text().await.expect("complete SSE body");
        let terminal: serde_json::Value = body
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .filter(|data| *data != "[DONE]")
            .map(|data| serde_json::from_str(data).expect("SSE JSON event"))
            .find(|event: &serde_json::Value| event["type"] == "response.completed")
            .expect("terminal event");
        assert_eq!(terminal["response"]["service_tier"], "default");
    }

    let requests = requests.lock().await;
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| request["service_tier"] == "priority"));
    gateway.abort();
    llm.abort();
}

#[tokio::test]
async fn test_null_prompt_cache_key_is_omitted_for_both_store_values() {
    let (llm_url, requests, llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, gateway) = spawn_gateway(fixture.state.clone()).await;
    for store in [false, true] {
        let response = reqwest::Client::new()
            .post(format!("{gateway_url}/v1/responses"))
            .json(&serde_json::json!({
                "model": "test", "input": "hi", "prompt_cache_key": null, "store": store
            }))
            .send()
            .await
            .expect("response request");
        assert_eq!(response.status(), StatusCode::OK);
        let _: serde_json::Value = response.json().await.expect("response body");
    }
    let requests = requests.lock().await;
    assert_eq!(requests.len(), 2);
    assert!(requests[0].get("prompt_cache_key").is_none());
    assert!(requests[1].get("prompt_cache_key").is_none());
    gateway.abort();
    llm.abort();
}

#[tokio::test]
async fn test_max_tool_calls_is_validated_for_both_store_values() {
    let (llm_url, requests, llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();
    for store in [false, true] {
        for (value, code) in [
            (serde_json::json!(0), "integer_below_min_value"),
            (serde_json::json!("2"), "invalid_type"),
        ] {
            let response = client
                .post(format!("{gateway_url}/v1/responses"))
                .json(&serde_json::json!({"model": "test", "input": "hi", "store": store, "max_tool_calls": value}))
                .send()
                .await
                .expect("response request");
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "store={store} value={value}"
            );
            let body: serde_json::Value = response.json().await.expect("error body");
            assert_eq!(body["error"]["type"], "invalid_request_error");
            assert_eq!(body["error"]["code"], code);
            assert_eq!(body["error"]["param"], "max_tool_calls");
        }
    }
    assert!(
        requests.lock().await.is_empty(),
        "invalid limits never reach the upstream"
    );

    let mut bodies = Vec::new();
    for store in [false, true] {
        let response = client
            .post(format!("{gateway_url}/v1/responses"))
            .json(&serde_json::json!({"model": "test", "input": "hi", "store": store, "max_tool_calls": 3}))
            .send()
            .await
            .expect("response request");
        assert_eq!(response.status(), StatusCode::OK);
        bodies.push(response.json::<serde_json::Value>().await.expect("response body"));
    }
    for body in bodies {
        assert_eq!(body["max_tool_calls"], 3, "the executor echoes the request limit");
    }
    let requests = requests.lock().await;
    assert!(requests[0].get("max_tool_calls").is_none());
    assert!(
        requests[1].get("max_tool_calls").is_none(),
        "the executor enforces the limit instead of forwarding it"
    );
    gateway.abort();
    llm.abort();
}

#[tokio::test]
async fn test_unsupported_parameters_are_rejected_for_both_store_values() {
    let (llm_url, requests, llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();
    let post = |request: serde_json::Value| client.post(format!("{gateway_url}/v1/responses")).json(&request).send();
    // `background: true` runs in background mode; background_responses_test covers its rejected combinations.
    let unsupported = [
        (
            "prompt",
            serde_json::json!({"id": "pmpt_1", "version": "2"}),
            "unsupported_parameter",
            "reusable prompt templates are not supported; send `instructions` and `input` instead of `prompt`",
        ),
        (
            "previous_input_messages",
            serde_json::json!([{"role": "user", "content": "My name is Zedoriah."}]),
            "unsupported_parameter",
            "previous_input_messages is not supported; send earlier turns as `input` items, or continue with `previous_response_id` or `conversation`",
        ),
        (
            "enable_response_messages",
            serde_json::json!(true),
            "unsupported_parameter",
            "enable_response_messages is not supported; the gateway does not return upstream input or output messages",
        ),
        (
            "background_options",
            serde_json::json!({"completion_window": "2h"}),
            "unsupported_parameter",
            "background_options is not supported; omit it, and a background response runs at once, as with the default `soonest` completion window",
        ),
    ];

    // All HTTP Responses requests validate before inference.
    for route in [
        serde_json::json!({"store": true, "stream": false}),
        serde_json::json!({"store": true, "stream": true}),
        serde_json::json!({"store": false, "stream": false}),
        serde_json::json!({"store": false, "stream": true}),
    ] {
        for (param, value, code, message) in &unsupported {
            let mut request = serde_json::json!({"model": "test", "input": "hi"});
            request
                .as_object_mut()
                .unwrap()
                .extend(route.as_object().unwrap().clone());
            request[*param] = value.clone();
            let response = post(request.clone()).await.expect("response request");
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{request}");
            let body: serde_json::Value = response.json().await.expect("error body");
            assert_eq!(
                body,
                serde_json::json!({"error": {
                    "message": message, "type": "invalid_request_error", "code": code, "param": param
                }}),
                "{request}"
            );
        }
    }
    assert!(
        requests.lock().await.is_empty(),
        "typed execution rejects before any upstream call"
    );

    // Typed execution accepts the explicit defaults and does not forward them.
    let response = post(serde_json::json!({
        "model": "test", "input": "hi", "store": true, "background": false, "prompt": null
    }))
    .await
    .expect("response request");
    assert_eq!(response.status(), StatusCode::OK);
    let forwarded = requests.lock().await.last().cloned().expect("forwarded request");
    assert!(
        forwarded.get("background").is_none() && forwarded.get("prompt").is_none(),
        "{forwarded}"
    );
    gateway.abort();
    llm.abort();
}

#[tokio::test]
async fn test_non_boolean_background_is_rejected_for_both_store_values() {
    let (llm_url, requests, llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();
    let post = |request: serde_json::Value| client.post(format!("{gateway_url}/v1/responses")).json(&request).send();
    let values = [
        (serde_json::json!(0), "an integer"),
        (serde_json::json!("false"), "a string"),
        (serde_json::json!({}), "an object"),
        (serde_json::json!([]), "an array"),
        (serde_json::json!(0.5), "a decimal number"),
    ];

    // Typed execution rejects the value before any upstream call.
    for (store, stream) in [(false, false), (false, true), (true, false), (true, true)] {
        for (value, kind) in &values {
            let request = serde_json::json!({
                "model": "test", "input": "hi", "store": store, "stream": stream, "background": value
            });
            let response = post(request.clone()).await.expect("response request");
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{request}");
            assert_eq!(
                response.json::<serde_json::Value>().await.expect("error body"),
                serde_json::json!({"error": {
                    "message": format!("Invalid type for 'background': expected a boolean, but got {kind} instead."),
                    "type": "invalid_request_error",
                    "code": "invalid_type",
                    "param": "background"
                }}),
                "{request}"
            );
        }
    }
    assert_eq!(
        requests.lock().await.len(),
        0,
        "typed execution never reaches the upstream"
    );
    gateway.abort();
    llm.abort();
}

/// An `mcp` selector naming a server the request does not declare fails as the Responses API fails it, before any
/// upstream call, whether stored or not and whether streamed or not.
#[tokio::test]
async fn test_mcp_tool_choice_naming_an_undeclared_server_is_rejected_before_upstream() {
    let (llm_url, requests, llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();
    for choice in [
        serde_json::json!({"type": "mcp", "server_label": "docs"}),
        serde_json::json!({
            "type": "allowed_tools", "mode": "auto", "tools": [{"type": "mcp", "server_label": "docs"}]
        }),
    ] {
        for (store, stream) in [(false, false), (true, false), (false, true), (true, true)] {
            let response = client
                .post(format!("{gateway_url}/v1/responses"))
                .json(
                    &serde_json::json!({"model": "test", "input": "hi", "store": store, "stream": stream,
                    "tool_choice": choice}),
                )
                .send()
                .await
                .expect("response request");
            let case = format!("{choice} store={store} stream={stream}");
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{case}");
            let body: serde_json::Value = response.json().await.expect("error body");
            assert_eq!(
                body["error"],
                serde_json::json!({"message": "MCP server 'docs' not found in 'tools' parameter.",
                    "type": "invalid_request_error", "code": null, "param": "tool_choice"}),
                "{case}"
            );
        }
    }
    assert!(
        requests.lock().await.is_empty(),
        "an undeclared MCP server never reaches the upstream"
    );
    gateway.abort();
    llm.abort();
}

/// The Responses API's envelope for a `tool_choice` naming no offered tool: a single selector carries
/// `validation_error`, an `allowed_tools` entry no code.
fn tool_choice_not_found(name: &str, code: Option<&str>) -> serde_json::Value {
    serde_json::json!({"error": {
        "message": format!("Tool choice '{name}' not found in 'tools' parameter."),
        "type": "invalid_request_error",
        "param": "tool_choice",
        "code": code
    }})
}

#[tokio::test]
async fn test_undeclared_function_tool_choice_is_rejected_before_upstream() {
    let (llm_url, requests, llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();
    let tools = serde_json::json!([{"type": "function", "name": "get_weather", "parameters": {"type": "object"}}]);
    for (choice, expected) in [
        (
            serde_json::json!({"type": "function", "name": "not_declared"}),
            tool_choice_not_found("not_declared", Some("validation_error")),
        ),
        (
            serde_json::json!({
                "type": "allowed_tools", "mode": "auto", "tools": [{"type": "function", "name": "not_declared"}]
            }),
            tool_choice_not_found("not_declared", None),
        ),
    ] {
        for (stream, background, multi_agent) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (true, false, true),
        ] {
            let mut body = serde_json::json!({
                "model": "test",
                "input": "hi",
                "store": true,
                "stream": stream,
                "background": background,
                "tools": tools,
                "tool_choice": choice
            });
            if multi_agent {
                body["multi_agent"] = serde_json::json!({"enabled": true});
            }
            let response = client
                .post(format!("{gateway_url}/v1/responses"))
                .json(&body)
                .send()
                .await
                .expect("response request");
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "stream={stream}, background={background}, multi_agent={multi_agent}, choice={choice}"
            );
            let body: serde_json::Value = response.json().await.expect("error body");
            assert_eq!(
                body, expected,
                "stream={stream}, background={background}, multi_agent={multi_agent}, choice={choice}"
            );
        }
    }
    assert!(
        requests.lock().await.is_empty(),
        "an undeclared function tool_choice never reaches the upstream"
    );

    // Continuation inheriting `tools` still rejects an undeclared `tool_choice` override.
    let first = client
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": "hi",
            "store": true,
            "tools": tools
        }))
        .send()
        .await
        .expect("first response");
    assert_eq!(first.status(), StatusCode::OK);
    let first_body: serde_json::Value = first.json().await.expect("first body");
    let first_id = first_body["id"].as_str().expect("response id");
    let continuation = client
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": "again",
            "store": true,
            "stream": true,
            "previous_response_id": first_id,
            "tool_choice": {"type": "function", "name": "not_declared"}
        }))
        .send()
        .await
        .expect("continuation response");
    assert_eq!(continuation.status(), StatusCode::BAD_REQUEST);
    let continuation_body: serde_json::Value = continuation.json().await.expect("continuation error body");
    assert_eq!(
        continuation_body,
        tool_choice_not_found("not_declared", Some("validation_error"))
    );
    assert_eq!(requests.lock().await.len(), 1);
    gateway.abort();
    llm.abort();
}

/// Only a selector naming no offered tool fails a stream with an HTTP status, as the Responses API does; another tool
/// configuration error raised before the first event still fails the stream it reports in.
#[tokio::test]
async fn test_streaming_reports_other_tool_config_errors_in_the_stream() {
    let (llm_url, requests, llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, gateway) = spawn_gateway(fixture.state.clone()).await;
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": "hi",
            "stream": true,
            "tools": [{"type": "function", "name": "get_weather", "parameters": {"type": "object"}}],
            "tool_choice": {"type": "custom", "name": "not_declared"}
        }))
        .send()
        .await
        .expect("response request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("stream body");
    assert!(body.contains("invalid tool config"), "{body}");
    assert!(requests.lock().await.is_empty(), "no inference runs");
    gateway.abort();
    llm.abort();
}

/// A selector stored before undeclared function selectors were rejected still continues when the follow-up sends
/// neither `tools` nor `tool_choice`: it is forwarded as the version that stored it forwarded it.
#[tokio::test]
async fn test_inherited_stored_function_selector_still_continues() {
    let (llm_url, requests, llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();
    let tools = serde_json::json!([{"type": "function", "name": "get_weather", "parameters": {"type": "object"}}]);
    for (declared, stored) in [
        (
            serde_json::json!({"type": "function", "name": "get_weather"}),
            serde_json::json!({"type": "function", "name": "not_declared"}),
        ),
        (
            serde_json::json!({"type": "allowed_tools", "mode": "auto", "tools": [{"type": "function", "name": "get_weather"}]}),
            serde_json::json!({"type": "allowed_tools", "mode": "auto", "tools": [{"type": "function", "name": "not_declared"}]}),
        ),
    ] {
        let first = client
            .post(format!("{gateway_url}/v1/responses"))
            .json(&serde_json::json!({
                "model": "test", "input": "hi", "store": true, "tools": tools, "tool_choice": declared
            }))
            .send()
            .await
            .expect("first response");
        assert_eq!(first.status(), StatusCode::OK);
        let first_id = first.json::<serde_json::Value>().await.expect("first body")["id"]
            .as_str()
            .expect("response id")
            .to_owned();
        // Rewrites the stored selector to one an earlier gateway version accepted and stored.
        let (metadata,): (String,) = sqlx::query_as("SELECT metadata FROM responses WHERE id = $1")
            .bind(&first_id)
            .fetch_one(fixture.pool.as_ref())
            .await
            .expect("stored metadata");
        let mut metadata: serde_json::Value = serde_json::from_str(&metadata).expect("metadata JSON");
        metadata["effective_tool_choice"] = stored.clone();
        sqlx::query("UPDATE responses SET metadata = $1 WHERE id = $2")
            .bind(metadata.to_string())
            .bind(&first_id)
            .execute(fixture.pool.as_ref())
            .await
            .expect("rewrite the stored selector");

        for stream in [false, true] {
            let sent = requests.lock().await.len();
            let continuation = client
                .post(format!("{gateway_url}/v1/responses"))
                .json(&serde_json::json!({
                    "model": "test", "input": "again", "store": true, "stream": stream, "previous_response_id": first_id
                }))
                .send()
                .await
                .expect("continuation response");
            let context = format!("stream={stream}, stored={stored}");
            let status = continuation.status();
            let body = continuation.text().await.expect("continuation body");
            assert_eq!(status, StatusCode::OK, "{context}: {body}");
            assert!(!body.contains("not found in 'tools' parameter"), "{context}: {body}");
            let requests = requests.lock().await;
            assert_eq!(requests.len(), sent + 1, "{context}");
            assert_eq!(
                requests[sent]["tool_choice"], stored,
                "{context}: the stored selector is forwarded as stored"
            );
        }

        // A selector the client sends is still checked against the inherited tools.
        let explicit = client
            .post(format!("{gateway_url}/v1/responses"))
            .json(&serde_json::json!({
                "model": "test", "input": "again", "store": true, "previous_response_id": first_id, "tool_choice": stored
            }))
            .send()
            .await
            .expect("explicit continuation response");
        assert_eq!(explicit.status(), StatusCode::BAD_REQUEST, "stored={stored}");
    }
    gateway.abort();
    llm.abort();
}

/// A multi-agent tree whose stored selector predates the function-selector check still continues: each stored agent,
/// the root and its child, is prepared with the root request's answer to whether its selector was inherited.
#[tokio::test]
async fn test_inherited_stored_function_selector_continues_a_multi_agent_tree() {
    // The root spawns a child, then every agent answers with its own message.
    let message = |turn: usize| {
        serde_json::json!({
            "id": format!("mock_{turn}"),
            "object": "response",
            "status": "completed",
            "model": "test",
            "created_at": 0,
            "output": [{
                "type": "message",
                "id": format!("msg_{turn}"),
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": "done", "annotations": []}]
            }]
        })
    };
    let spawn = serde_json::json!({
        "id": "mock_spawn",
        "object": "response",
        "status": "completed",
        "model": "test",
        "created_at": 0,
        "output": [{
            "type": "function_call",
            "id": "fc_spawn",
            "call_id": "call_spawn",
            "name": "spawn_agent",
            "arguments": "{\"task_name\":\"weather\",\"message\":\"Check the weather.\"}",
            "status": "completed"
        }]
    });
    let (llm_url, requests, llm) =
        spawn_mock_vllm_json_capture_sequence(std::iter::once(spawn).chain((0..8).map(message)).collect()).await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();
    let first = client
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test", "input": "hi", "store": true, "multi_agent": {"enabled": true},
            "tools": [{"type": "function", "name": "get_weather", "parameters": {"type": "object"}}],
            "tool_choice": {"type": "allowed_tools", "mode": "auto", "tools": [{"type": "function", "name": "get_weather"}]}
        }))
        .send()
        .await
        .expect("first response");
    let status = first.status();
    let first: serde_json::Value = first.json().await.expect("first body");
    assert_eq!(status, StatusCode::OK, "{first}");
    let first_id = first["id"].as_str().expect("response id").to_owned();
    let stored = serde_json::json!({
        "type": "allowed_tools", "mode": "auto", "tools": [{"type": "function", "name": "not_declared"}]
    });
    let (metadata,): (String,) = sqlx::query_as("SELECT metadata FROM responses WHERE id = $1")
        .bind(&first_id)
        .fetch_one(fixture.pool.as_ref())
        .await
        .expect("stored metadata");
    let mut metadata: serde_json::Value = serde_json::from_str(&metadata).expect("metadata JSON");
    let agents = metadata["multi_agent_tree"]["agents"]
        .as_array()
        .expect("the first turn stored an agent tree");
    assert_eq!(
        agents.len(),
        2,
        "the stored tree holds the root and its child: {agents:?}"
    );
    metadata["effective_tool_choice"] = stored.clone();
    sqlx::query("UPDATE responses SET metadata = $1 WHERE id = $2")
        .bind(metadata.to_string())
        .bind(&first_id)
        .execute(fixture.pool.as_ref())
        .await
        .expect("rewrite the stored selector");

    let sent = requests.lock().await.len();
    let continuation = client
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test", "input": "again", "store": true, "previous_response_id": first_id
        }))
        .send()
        .await
        .expect("continuation response");
    let status = continuation.status();
    let body = continuation.text().await.expect("continuation body");
    assert_eq!(status, StatusCode::OK, "{body}");
    let requests = requests.lock().await;
    assert!(requests.len() > sent, "{body}");
    for request in &requests[sent..] {
        assert_eq!(
            request["tool_choice"], stored,
            "every agent forwards the stored selector as stored"
        );
    }
    gateway.abort();
    llm.abort();
}

/// A compaction turn runs no agent, yet stores its selector, so the selector is checked against the declared tools
/// before the turn runs, with or without `multi_agent`.
#[tokio::test]
async fn test_compaction_turn_rejects_an_undeclared_function_selector() {
    let (llm_url, requests, llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();
    let input =
        serde_json::json!([{"type": "message", "role": "user", "content": "hi"}, {"type": "compaction_trigger"}]);
    let tools = serde_json::json!([{"type": "function", "name": "get_weather", "parameters": {"type": "object"}}]);
    let name = "not_declared";
    for multi_agent in [false, true] {
        let mut body = serde_json::json!({
            "model": "test", "input": input, "store": true, "tools": tools,
            "tool_choice": {"type": "function", "name": name}
        });
        if multi_agent {
            body["multi_agent"] = serde_json::json!({"enabled": true});
        }
        let response = client
            .post(format!("{gateway_url}/v1/responses"))
            .json(&body)
            .send()
            .await
            .expect("compaction request");
        let status = response.status();
        let body: serde_json::Value = response.json().await.expect("error body");
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
        assert_eq!(body, tool_choice_not_found(name, Some("validation_error")));
    }
    assert!(requests.lock().await.is_empty(), "no compaction summary is requested");
    let stored = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM responses")
        .fetch_one(fixture.pool.as_ref())
        .await
        .expect("count responses");
    assert_eq!(stored, 0, "a rejected compaction turn stores nothing");
    gateway.abort();
    llm.abort();
}

/// Only discovery confirms an MCP name in a function selector, and it runs before the first event: a name the server
/// does not expose gets a 400 on JSON and streamed requests, single-agent and multi-agent, and one it exposes is forced
/// upstream.
#[tokio::test]
async fn test_mcp_function_selector_is_checked_after_discovery() {
    let mcp_url = spawn_forecast_mcp().await;
    let (llm_url, requests, llm) = spawn_mock_vllm_json_capture_body(serde_json::json!({
        "id": "mock_id",
        "object": "response",
        "status": "completed",
        "model": "test",
        "created_at": 0,
        "output": [{
            "type": "message",
            "id": "msg_done",
            "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": "done", "annotations": []}]
        }]
    }))
    .await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();
    let tools = serde_json::json!([{
        "type": "mcp", "server_label": "stub", "server_url": mcp_url, "require_approval": "never"
    }]);
    for (stream, multi_agent) in [(false, false), (true, false), (false, true), (true, true)] {
        for (name, offered) in [("mcp__stub__missing", false), ("mcp__stub__forecast", true)] {
            if offered && stream && multi_agent {
                // This JSON-only mock never ends a streamed multi-agent run, whatever the selector.
                continue;
            }
            let context = format!("stream={stream}, multi_agent={multi_agent}, name={name}");
            let mut body = serde_json::json!({
                "model": "test", "input": "hi", "store": true, "stream": stream, "tools": tools,
                "tool_choice": {"type": "function", "name": name}
            });
            if multi_agent {
                body["multi_agent"] = serde_json::json!({"enabled": true});
            }
            let sent = requests.lock().await.len();
            let response = client
                .post(format!("{gateway_url}/v1/responses"))
                .json(&body)
                .send()
                .await
                .expect("response request");
            let status = response.status();
            let body = response.text().await.expect("response body");
            let requests = requests.lock().await;
            if offered {
                assert_eq!(status, StatusCode::OK, "{context}: {body}");
                assert!(!body.contains("not found in 'tools' parameter"), "{context}: {body}");
                assert_eq!(requests.len(), sent + 1, "{context}");
                assert_eq!(requests[sent]["tool_choice"]["name"], name, "{context}");
            } else {
                assert_eq!(status, StatusCode::BAD_REQUEST, "{context}: {body}");
                let body: serde_json::Value = serde_json::from_str(&body).expect("JSON error body");
                assert_eq!(body, tool_choice_not_found(name, Some("validation_error")), "{context}");
                assert_eq!(requests.len(), sent, "{context}: no inference runs");
            }
        }
    }
    gateway.abort();
    llm.abort();
}

/// A `function` selector may force a multi-agent collaboration tool, which the executor offers upstream as a
/// function; without multi-agent the name is not declared.
#[tokio::test]
async fn test_function_tool_choice_may_force_a_collaboration_tool() {
    // Each upstream call answers with its own message, as a model would; a repeated item ID is not a new turn.
    let (llm_url, requests, llm) = spawn_mock_vllm_json_capture_sequence(
        (0..10)
            .map(|turn| {
                serde_json::json!({
                    "id": format!("mock_{turn}"),
                    "object": "response",
                    "status": "completed",
                    "model": "test",
                    "created_at": 0,
                    "output": [{
                        "type": "message",
                        "id": format!("msg_{turn}"),
                        "role": "assistant",
                        "status": "completed",
                        "content": [{"type": "output_text", "text": "done", "annotations": []}]
                    }]
                })
            })
            .collect(),
    )
    .await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();
    let forced = serde_json::json!({"type": "function", "name": "list_agents"});
    for multi_agent in [true, false] {
        let mut body = serde_json::json!({"model": "test", "input": "hi", "store": true, "tool_choice": forced});
        if multi_agent {
            body["multi_agent"] = serde_json::json!({"enabled": true});
        }
        let response = client
            .post(format!("{gateway_url}/v1/responses"))
            .json(&body)
            .send()
            .await
            .expect("response request");
        let status = response.status();
        let body: serde_json::Value = response.json().await.expect("response body");
        if multi_agent {
            assert_eq!(status, StatusCode::OK, "{body}");
            let requests = requests.lock().await;
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0]["tool_choice"], forced);
        } else {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body, tool_choice_not_found("function", Some("validation_error")));
            assert_eq!(
                requests.lock().await.len(),
                1,
                "a rejected selector never reaches the upstream"
            );
        }
    }
    gateway.abort();
    llm.abort();
}

#[tokio::test]
async fn test_stateful_request_forwards_text_configuration() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let text = serde_json::json!({
        "format": {
            "type": "json_schema",
            "name": "weather",
            "schema": {
                "type": "object",
                "properties": {"city": {"type": "string"}},
                "required": ["city"],
                "additionalProperties": false
            },
            "strict": true,
            "x-format-extension": "kept"
        },
        "verbosity": "low",
        "x-text-extension": {"enabled": true}
    });

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": "hi",
            "text": text,
            "store": true,
            "stream": false
        }))
        .send()
        .await
        .expect("stateful response request");

    assert_eq!(response.status(), StatusCode::OK);
    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["text"], text);
}

#[tokio::test]
async fn test_stateful_request_preserves_json_schema_property_order() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture_bytes().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let request_body = r#"{"model":"test","input":"hi","store":true,"stream":false,"text":{"format":{"type":"json_schema","name":"ordered","schema":{"type":"object","properties":{"outer_z":{"type":"object","properties":{"inner_z":{"type":"string"},"inner_a":{"type":"string"}}},"outer_a":{"type":"string"}},"required":["outer_z","outer_a"],"additionalProperties":false},"strict":true}}}"#;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .header("Content-Type", "application/json")
        .body(request_body)
        .send()
        .await
        .expect("stateful response request");

    assert_eq!(response.status(), StatusCode::OK);
    let requests = requests.lock().await;
    let upstream = std::str::from_utf8(&requests[0]).expect("upstream request should be UTF-8 JSON");
    let outer_z = upstream
        .find("\"outer_z\"")
        .expect("outer_z property should be forwarded");
    let outer_a = upstream
        .find("\"outer_a\"")
        .expect("outer_a property should be forwarded");
    let inner_z = upstream
        .find("\"inner_z\"")
        .expect("inner_z property should be forwarded");
    let inner_a = upstream
        .find("\"inner_a\"")
        .expect("inner_a property should be forwarded");
    assert!(outer_z < outer_a, "outer schema property order changed: {upstream}");
    assert!(inner_z < inner_a, "nested schema property order changed: {upstream}");
}

#[tokio::test]
async fn test_executor_route_rejects_malformed_text_configuration_before_upstream() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": "hi",
            "text": {"format": {"type": "json_schema", "name": "missing_schema"}},
            "tools": [{"type": "web_search_preview"}],
            "store": false,
            "stream": false
        }))
        .send()
        .await
        .expect("malformed executor-bound response request");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        requests.lock().await.is_empty(),
        "invalid request must not reach upstream"
    );
}

#[tokio::test]
async fn test_gateway_normalization_preserves_ignore_eos() {
    let (llm_url, requests, llm_handle) = spawn_mock_vllm_json_capture().await;
    let (gw_url, gateway_handle) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;
    let client = reqwest::Client::new();

    for ignore_eos in [None, Some(false), Some(true)] {
        let mut body = serde_json::json!({
            "model": "test",
            "input": "hi",
            "tools": [{"type": "web_search_preview"}],
            "max_output_tokens": 183,
            "store": false,
            "stream": false
        });
        if let Some(value) = ignore_eos {
            body["ignore_eos"] = value.into();
        }
        let response = client
            .post(format!("{gw_url}/v1/responses"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let captured = requests.lock().await;
        let upstream = captured.last().expect("request should reach upstream");
        assert_eq!(
            upstream.get("ignore_eos"),
            ignore_eos.map(serde_json::Value::Bool).as_ref()
        );
        assert_eq!(upstream["max_output_tokens"], 183);
    }

    assert_eq!(requests.lock().await.len(), 3);
    gateway_handle.abort();
    llm_handle.abort();
    let _ = tokio::join!(gateway_handle, llm_handle);
}

#[tokio::test]
async fn test_gateway_normalization_preserves_parallel_tool_calls() {
    // Arrange
    let (llm_url, requests, _h1) = spawn_mock_vllm_json_capture().await;
    let (gw_url, _h2) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;

    // Act
    let resp = reqwest::Client::new()
        .post(format!("{gw_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": [{"type": "message", "role": "user", "content": "hi"}],
            "tools": [{"type": "web_search_preview"}],
            "parallel_tool_calls": false,
            "store": false,
            "stream": false
        }))
        .send()
        .await
        .unwrap();

    // Assert
    assert_eq!(resp.status(), 200);
    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["parallel_tool_calls"], false);
}

#[tokio::test]
async fn test_gateway_normalization_allows_parallel_tool_calls_true() {
    // Arrange
    let (llm_url, requests, _h1) = spawn_mock_vllm_json_capture().await;
    let (gw_url, _h2) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;

    // Act
    let resp = reqwest::Client::new()
        .post(format!("{gw_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": [{"type": "message", "role": "user", "content": "hi"}],
            "tools": [{"type": "web_search_preview"}],
            "parallel_tool_calls": true,
            "store": false,
            "stream": false
        }))
        .send()
        .await
        .unwrap();

    // Assert
    assert_eq!(resp.status(), 200);
    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["parallel_tool_calls"], true);
}

#[tokio::test]
async fn test_store_false_executes_large_json_body() {
    // Arrange
    let (llm_url, requests, _h1) = spawn_mock_vllm_json_capture().await;
    let (gw_url, _h2) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;
    let prompt = "x".repeat(100 * 1024);

    // Act
    let resp = reqwest::Client::new()
        .post(format!("{gw_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": [{"type": "message", "role": "user", "content": prompt}],
            "store": false,
            "stream": false
        }))
        .send()
        .await
        .unwrap();

    // The gateway accepts this below-limit request through the executor.
    assert_eq!(resp.status(), 200);
    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["store"], false);
    assert_eq!(requests[0]["stream"], false);
    assert_eq!(requests[0]["input"][0]["content"].as_str().unwrap().len(), 100 * 1024);
}

#[tokio::test]
async fn test_store_false_executes_sse_without_storage() {
    // Arrange
    let (llm_url, _requests, _h1) = spawn_tool_search_sse_sequence(vec![final_message_sse()]).await;
    let (gw_url, _h2) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;

    // Act
    let resp = reqwest::Client::new()
        .post(format!("{gw_url}/v1/responses"))
        .json(&serde_json::json!({"model":"test","input":[{"type":"message","role":"user","content":"hi"}],"store":false,"stream":true}))
        .send()
        .await
        .unwrap();

    // The executor emits a complete SSE response without requiring storage.
    assert_eq!(resp.status(), 200);
    assert!(
        resp.headers()["content-type"]
            .to_str()
            .unwrap()
            .contains("event-stream")
    );
    let events = sse_events(&resp.text().await.unwrap());
    let terminal = events.last().unwrap();
    assert_eq!(terminal["type"], "response.completed");
    assert_eq!(terminal["response"]["store"], false);
    assert!(terminal["response"]["id"].as_str().unwrap().starts_with("resp_"));
}

#[tokio::test]
async fn test_store_true_hides_internal_persistence_error_details() {
    // Arrange — mock vLLM returns 200, but the executor cannot persist into the disabled test store.
    let (llm_url, _h1) = spawn_mock_vllm_json().await;
    let (gw_url, _h2) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;

    // Act
    let resp = reqwest::Client::new()
        .post(format!("{gw_url}/v1/responses"))
        .json(&serde_json::json!({"model":"test","input":[{"type":"message","role":"user","content":"hi"}],"store":true,"stream":false}))
        .send()
        .await
        .unwrap();

    // Assert — a stored request never reports success without durable state.
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = resp.text().await.unwrap();
    assert!(body.contains("failed to persist response"), "{body}");
    assert!(!body.contains("storage not configured or disabled"), "{body}");
}

#[tokio::test]
async fn test_streaming_store_true_hides_persistence_details_without_sequence_gap() {
    let (llm_url, _requests, _h1) = spawn_tool_search_sse_sequence(vec![final_message_sse()]).await;
    let (gw_url, _h2) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;

    let resp = reqwest::Client::new()
        .post(format!("{gw_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": [{"type": "message", "role": "user", "content": "hi"}],
            "store": true,
            "stream": true
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.text().await.unwrap();
    assert!(body.contains("\"type\":\"error\""), "{body}");
    assert!(body.contains("failed to persist response"), "{body}");
    assert!(body.contains("\"status\":500"), "{body}");
    assert!(body.contains("\"type\":\"server_error\""), "{body}");
    assert!(body.contains("\"code\":\"server_error\""), "{body}");
    assert!(!body.contains("storage not configured or disabled"), "{body}");
    assert!(body.contains("\"sequence_number\":0"), "{body}");
    assert!(body.contains("data: [DONE]"), "{body}");
    assert!(!body.contains("\"type\":\"response.completed\""), "{body}");
}

#[tokio::test]
async fn http_json_conversation_turn_appends_after_a_turn_stored_while_it_ran() {
    // Arrange
    let upstream_body = serde_json::json!({
        "id": "resp_upstream_stale_json",
        "object": "response",
        "status": "completed",
        "model": "test-model",
        "output": [],
        "created_at": 0
    })
    .to_string();
    let (mock, arrived, release) = MockResponsesServer::start_gated_json(upstream_body).await;
    let fixture = storage_backed_state(&mock.url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();
    let conversation_id = create_conversation(&client, &gateway_url).await;

    // Act
    let response_task = {
        let client = client.clone();
        let gateway_url = gateway_url.clone();
        let conversation_id = conversation_id.clone();
        tokio::spawn(async move {
            client
                .post(format!("{gateway_url}/v1/responses"))
                .json(&serde_json::json!({
                    "model": "test-model",
                    "input": [{"type": "message", "role": "user", "content": "later turn"}],
                    "conversation_id": conversation_id,
                    "store": true,
                    "stream": false
                }))
                .send()
                .await
                .expect("response request")
        })
    };
    arrived.await.expect("upstream request should arrive after rehydration");
    persist_competing_turn(&fixture.pool, &conversation_id).await;
    release.send(()).expect("release gated JSON response");
    let response = response_task.await.expect("response task");

    // Assert
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<serde_json::Value>().await.expect("response JSON");
    assert_eq!(body["status"], "completed");
    let response_id = body["id"].as_str().expect("gateway response ID");
    assert_turn_appended_after_competing_turn(&fixture.pool, &conversation_id, response_id).await;
}

#[tokio::test]
async fn http_sse_conversation_turn_appends_after_a_turn_stored_while_it_streamed() {
    // Arrange
    let (first_chunk, terminal_chunk) = gated_sse_chunks();
    let (mock, arrived, release) = MockResponsesServer::start_gated_sse(first_chunk, terminal_chunk).await;
    let fixture = storage_backed_state(&mock.url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();
    let conversation_id = create_conversation(&client, &gateway_url).await;

    // Act
    let mut response = client
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test-model",
            "input": [{"type": "message", "role": "user", "content": "later turn"}],
            "conversation_id": conversation_id,
            "store": true,
            "stream": true
        }))
        .send()
        .await
        .expect("streaming response request");
    assert_eq!(response.status(), StatusCode::OK);
    arrived.await.expect("upstream request should arrive after rehydration");

    let mut body = String::new();
    while !body.contains("\"type\":\"response.output_text.delta\"") {
        let chunk = response
            .chunk()
            .await
            .expect("stream chunk")
            .expect("stream should contain a delta before completion");
        body.push_str(std::str::from_utf8(&chunk).expect("SSE should be UTF-8"));
    }
    assert!(body.contains("\"delta\":\"partial\""), "{body}");

    persist_competing_turn(&fixture.pool, &conversation_id).await;
    release.send(()).expect("release gated SSE response");
    while let Some(chunk) = response.chunk().await.expect("stream chunk") {
        body.push_str(std::str::from_utf8(&chunk).expect("SSE should be UTF-8"));
    }

    // Assert
    let events = sse_events(&body);
    let response_id = events
        .iter()
        .find(|event| event["type"] == "response.created")
        .and_then(|event| event["response"]["id"].as_str())
        .expect("gateway response ID from response.created");
    assert_eq!(
        events.last().expect("terminal SSE event")["type"],
        "response.completed",
        "{body}"
    );
    assert!(events.iter().all(|event| event["type"] != "error"), "{body}");
    assert_turn_appended_after_competing_turn(&fixture.pool, &conversation_id, response_id).await;
}

#[tokio::test]
async fn test_oversized_body_returns_413() {
    // Arrange — LLM is never reached (gateway rejects the body first)
    let (llm_url, _h1) = spawn_mock_llm().await;
    let (gw_url, _h2) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;

    // Act — 11 MB body
    let resp = reqwest::Client::new()
        .post(format!("{gw_url}/v1/responses"))
        .header("Content-Type", "application/json")
        .body("x".repeat(11 * 1024 * 1024))
        .send()
        .await
        .unwrap();

    // Assert
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

/// The configured ceiling covers the serialized request, so a body only a few
/// hundred bytes long is rejected once the limit is lowered to match.
#[tokio::test]
async fn test_configured_request_size_limit_rejects_oversized_body() {
    // Arrange — a 500-byte ceiling; the LLM is never reached.
    let (llm_url, _h1) = spawn_mock_llm().await;
    let state = test_state_with_max_request_body_size(&test_config(&llm_url), SMALL_REQUEST_SIZE_LIMIT).await;
    let (gw_url, _h2) = spawn_gateway(state).await;

    // Act
    let resp = reqwest::Client::new()
        .post(format!("{gw_url}/v1/responses"))
        .header("Content-Type", "application/json")
        .body("x".repeat(SMALL_REQUEST_SIZE_LIMIT.get() + 1))
        .send()
        .await
        .unwrap();

    // Assert
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        resp.json::<serde_json::Value>().await.unwrap()["error"]["code"],
        "body_too_large"
    );
}

#[tokio::test]
async fn test_configured_request_size_limit_rejects_oversized_compaction_body() {
    // Arrange — `/v1/responses/compact` reads through the same configured ceiling.
    let (llm_url, _h1) = spawn_mock_llm().await;
    let state = test_state_with_max_request_body_size(&test_config(&llm_url), SMALL_REQUEST_SIZE_LIMIT).await;
    let (gw_url, _h2) = spawn_gateway(state).await;

    // Act
    let resp = reqwest::Client::new()
        .post(format!("{gw_url}/v1/responses/compact"))
        .header("Content-Type", "application/json")
        .body("x".repeat(SMALL_REQUEST_SIZE_LIMIT.get() + 1))
        .send()
        .await
        .unwrap();

    // Assert
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn test_raised_request_size_limit_admits_larger_body() {
    // Arrange — the same payload shape that a 500-byte ceiling would reject.
    let (llm_url, requests, _h1) = spawn_mock_vllm_json_capture().await;
    let state =
        test_state_with_max_request_body_size(&test_config(&llm_url), NonZeroUsize::new(64 * 1024).expect("nonzero"))
            .await;
    let (gw_url, _h2) = spawn_gateway(state).await;
    let prompt = "x".repeat(4 * 1024);

    // Act
    let resp = reqwest::Client::new()
        .post(format!("{gw_url}/v1/responses"))
        .json(&serde_json::json!({
            "model": "test",
            "input": [{"type": "message", "role": "user", "content": prompt}],
            "store": false,
            "stream": false
        }))
        .send()
        .await
        .unwrap();

    // Assert — the raised ceiling lets the request through to the upstream.
    assert_eq!(resp.status(), StatusCode::OK);
    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["input"][0]["content"].as_str().unwrap().len(), 4 * 1024);
}

// --- Image preservation through the Responses HTTP transport (issue #253) ---
//
// A 1x1 red PNG and a 1x1 blue PNG, inline as data URLs. They are real, valid
// PNGs with distinguishable pixels, so an ordering assertion cannot pass by
// accident, and no binary fixture has to ship with the tests. The gateway never
// decodes them: decoding and preprocessing stay in vLLM.
const RED_PIXEL_PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR42mP4z8AAAAMBAQD3A0FDAAAAAElFTkSuQmCC";
const BLUE_PIXEL_PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR42mNgYPgPAAEDAQA2dBFAAAAAAElFTkSuQmCC";

fn image_part(image_url: &str, detail: Option<&str>) -> serde_json::Value {
    match detail {
        Some(detail) => serde_json::json!({"type": "input_image", "image_url": image_url, "detail": detail}),
        None => serde_json::json!({"type": "input_image", "image_url": image_url}),
    }
}

/// Spawn a mock vLLM that captures every request body and answers each one with a
/// distinct completed assistant message, so a stored turn rehydrates real history.
async fn spawn_mock_vllm_json_capture_answers()
-> (String, Arc<Mutex<Vec<serde_json::Value>>>, tokio::task::JoinHandle<()>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let route_requests = Arc::clone(&requests);
    let turn = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = Router::new().route(
        "/v1/responses",
        post(move |body: Bytes| {
            let route_requests = Arc::clone(&route_requests);
            let turn = Arc::clone(&turn);
            async move {
                let body = serde_json::from_slice::<serde_json::Value>(&body).unwrap();
                route_requests.lock().await.push(body);
                let index = turn.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let payload = serde_json::json!({
                    "id": format!("resp_upstream_{index}"),
                    "object": "response",
                    "status": "completed",
                    "model": "test",
                    "created_at": 0,
                    "output": [{
                        "id": format!("msg_upstream_{index}"),
                        "type": "message",
                        "role": "assistant",
                        "status": "completed",
                        "content": [{"type": "output_text", "text": format!("ANSWER {index}")}]
                    }]
                });
                axum::response::Response::builder()
                    .status(200)
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(payload.to_string()))
                    .unwrap()
                    .into_response()
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), requests, handle)
}

async fn post_response(gateway_url: &str, body: &serde_json::Value) -> serde_json::Value {
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .json(body)
        .send()
        .await
        .expect("response request");
    assert_eq!(response.status(), StatusCode::OK);
    response.json().await.expect("response JSON")
}

#[tokio::test]
async fn test_http_preserves_mixed_text_and_image_ordering() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let content = serde_json::json!([
        {"type": "input_text", "text": "first"},
        image_part(RED_PIXEL_PNG, Some("low")),
        {"type": "input_text", "text": "between"},
        image_part(BLUE_PIXEL_PNG, Some("high")),
        {"type": "input_text", "text": "last"}
    ]);

    post_response(
        &gateway_url,
        &serde_json::json!({
            "model": "test",
            "input": [{"type": "message", "role": "user", "content": content}],
            "store": true,
            "stream": false
        }),
    )
    .await;

    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]["input"][0]["content"], content,
        "mixed text and image parts must reach vLLM in the order the client sent them"
    );
}

#[tokio::test]
async fn test_http_preserves_multiple_images_across_messages() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let input = serde_json::json!([
        {
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "look at this"}, image_part(RED_PIXEL_PNG, None)]
        },
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "I see red."}]},
        {
            "type": "message",
            "role": "user",
            "content": [image_part(BLUE_PIXEL_PNG, None), {"type": "input_text", "text": "and this?"}]
        }
    ]);

    post_response(
        &gateway_url,
        &serde_json::json!({"model": "test", "input": input, "store": true, "stream": false}),
    )
    .await;

    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1);
    let mut expected_input = input.clone();
    expected_input[0]["content"][1]["detail"] = "auto".into();
    expected_input[2]["content"][0]["detail"] = "auto".into();
    assert_eq!(requests[0]["input"], expected_input);
    let images = requests[0]["input"]
        .as_array()
        .expect("input items")
        .iter()
        .filter_map(|item| item["content"].as_array())
        .flatten()
        .filter(|part| part["type"] == "input_image")
        .map(|part| part["image_url"].as_str().expect("image URL"))
        .collect::<Vec<_>>();
    assert_eq!(
        images,
        vec![RED_PIXEL_PNG, BLUE_PIXEL_PNG],
        "each turn's image must survive, in turn order"
    );
}

#[tokio::test]
async fn test_http_client_view_image_tool_output_reaches_next_round() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let tool_output = serde_json::json!([
        {"type": "input_text", "text": "attached local image path: diagram.png"},
        image_part(RED_PIXEL_PNG, None)
    ]);

    post_response(
        &gateway_url,
        &serde_json::json!({
            "model": "test",
            "tools": [{
                "type": "function",
                "name": "view_image",
                "description": "Attach a local image to the conversation.",
                "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}
            }],
            "input": [
                {"type": "message", "role": "user", "content": "look at diagram.png"},
                {
                    "type": "function_call",
                    "call_id": "call_view_image_1",
                    "name": "view_image",
                    "arguments": "{\"path\":\"diagram.png\"}"
                },
                {"type": "function_call_output", "call_id": "call_view_image_1", "output": tool_output}
            ],
            "store": true,
            "stream": false
        }),
    )
    .await;

    let requests = requests.lock().await;
    let output = requests[0]["input"]
        .as_array()
        .expect("input items")
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .map(|item| &item["output"])
        .expect("client tool output should reach the next inference round");
    assert!(
        output.is_array(),
        "structured tool output must stay an array, not an escaped JSON string: {output}"
    );
    assert_eq!(output, &tool_output);
}

#[tokio::test]
async fn test_http_custom_tool_image_output_normalizes_without_stringifying() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let tool_output = serde_json::json!([
        {"type": "input_text", "text": "screenshot"},
        image_part(BLUE_PIXEL_PNG, Some("auto"))
    ]);

    post_response(
        &gateway_url,
        &serde_json::json!({
            "model": "test",
            "tools": [{"type": "custom", "name": "grab_screenshot", "description": "Capture the screen."}],
            "input": [
                {
                    "type": "custom_tool_call",
                    "id": "ctc_1",
                    "call_id": "call_custom_1",
                    "name": "grab_screenshot",
                    "input": "screen",
                    "status": "completed"
                },
                {"type": "custom_tool_call_output", "call_id": "call_custom_1", "output": tool_output}
            ],
            "store": true,
            "stream": false
        }),
    )
    .await;

    let requests = requests.lock().await;
    let output = requests[0]["input"]
        .as_array()
        .expect("input items")
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .map(|item| &item["output"])
        .expect("a custom-tool output must normalize to a function-tool output");
    assert!(
        output.is_array(),
        "normalization must not stringify the array: {output}"
    );
    assert_eq!(output, &tool_output);
}

#[tokio::test]
async fn test_http_previous_response_id_continuation_preserves_images() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture_answers().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let content = serde_json::json!([
        {"type": "input_text", "text": "describe this"},
        image_part(RED_PIXEL_PNG, Some("low"))
    ]);

    let first = post_response(
        &gateway_url,
        &serde_json::json!({
            "model": "test",
            "input": [{"type": "message", "role": "user", "content": content}],
            "store": true,
            "stream": false
        }),
    )
    .await;
    let previous_response_id = first["id"].as_str().expect("stored response ID");

    post_response(
        &gateway_url,
        &serde_json::json!({
            "model": "test",
            "previous_response_id": previous_response_id,
            "input": [{"type": "message", "role": "user", "content": "and now?"}],
            "store": true,
            "stream": false
        }),
    )
    .await;

    let requests = requests.lock().await;
    assert_eq!(requests.len(), 2);
    let history = requests[1]["input"].as_array().expect("rehydrated history");
    assert_eq!(
        history[0]["content"], content,
        "the stored image must survive the round trip through the response store"
    );
    assert_eq!(history[1]["role"], "assistant");
    assert_eq!(history[2]["content"], "and now?");
}

#[tokio::test]
async fn test_http_typed_path_preserves_extension_fields_on_image_parts() {
    // The typed store=true path must forward a known part exactly as sent,
    // unmodeled fields included, and persist them for continuation — the same
    // guarantee the raw store=false path gives by forwarding bytes verbatim.
    // Tool-output parts share the same content structs; their round trip is
    // covered by the core unit tests.
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture_answers().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let content = serde_json::json!([
        {"type": "input_text", "text": "describe this", "x_future_text": 1},
        {"type": "input_image", "image_url": RED_PIXEL_PNG, "detail": "low", "x_future_field": "kept"}
    ]);
    let first = post_response(
        &gateway_url,
        &serde_json::json!({
            "model": "test",
            "input": [{"type": "message", "role": "user", "content": content}],
            "store": true,
            "stream": false
        }),
    )
    .await;
    let previous_response_id = first["id"].as_str().expect("stored response ID");

    post_response(
        &gateway_url,
        &serde_json::json!({
            "model": "test",
            "previous_response_id": previous_response_id,
            "input": [{"type": "message", "role": "user", "content": "and now?"}],
            "store": true,
            "stream": false
        }),
    )
    .await;

    let requests = requests.lock().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0]["input"][0]["content"], content,
        "extension fields must be forwarded on the first turn"
    );
    let history = requests[1]["input"].as_array().expect("rehydrated history");
    assert_eq!(
        history[0]["content"], content,
        "extension fields must survive persistence and rehydration"
    );
    assert_eq!(history[2]["content"], "and now?");
}

#[tokio::test]
async fn test_http_conversation_rehydration_preserves_images() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture_answers().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();
    let conversation_id = create_conversation(&client, &gateway_url).await;
    let content = serde_json::json!([
        {"type": "input_text", "text": "conversation image"},
        image_part(BLUE_PIXEL_PNG, None)
    ]);

    post_response(
        &gateway_url,
        &serde_json::json!({
            "model": "test",
            "conversation_id": conversation_id,
            "input": [{"type": "message", "role": "user", "content": content}],
            "store": true,
            "stream": false
        }),
    )
    .await;
    post_response(
        &gateway_url,
        &serde_json::json!({
            "model": "test",
            "conversation_id": conversation_id,
            "input": [{"type": "message", "role": "user", "content": "follow up"}],
            "store": true,
            "stream": false
        }),
    )
    .await;

    let requests = requests.lock().await;
    assert_eq!(requests.len(), 2);
    let history = requests[1]["input"].as_array().expect("rehydrated history");
    let mut expected_content = content.clone();
    expected_content[1]["detail"] = "auto".into();
    assert_eq!(history[0]["content"], expected_content);
    assert_eq!(history.last().expect("newest turn")["content"], "follow up");
}

#[tokio::test]
async fn test_http_stored_tool_image_output_survives_continuation() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture_answers().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let tool_output = serde_json::json!([
        {"type": "input_text", "text": "attached local image path: diagram.png"},
        image_part(RED_PIXEL_PNG, None)
    ]);

    let first = post_response(
        &gateway_url,
        &serde_json::json!({
            "model": "test",
            "tools": [{
                "type": "function",
                "name": "view_image",
                "description": "Attach a local image to the conversation.",
                "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}
            }],
            "input": [
                {"type": "message", "role": "user", "content": "look at diagram.png"},
                {
                    "type": "function_call",
                    "call_id": "call_view_image_1",
                    "name": "view_image",
                    "arguments": "{\"path\":\"diagram.png\"}"
                },
                {"type": "function_call_output", "call_id": "call_view_image_1", "output": tool_output}
            ],
            "store": true,
            "stream": false
        }),
    )
    .await;

    post_response(
        &gateway_url,
        &serde_json::json!({
            "model": "test",
            "previous_response_id": first["id"].as_str().expect("stored response ID"),
            "input": [{"type": "message", "role": "user", "content": "describe it"}],
            "store": true,
            "stream": false
        }),
    )
    .await;

    let requests = requests.lock().await;
    let stored_output = requests[1]["input"]
        .as_array()
        .expect("rehydrated history")
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .map(|item| &item["output"])
        .expect("the stored tool output must rehydrate");
    assert!(stored_output.is_array(), "persistence must not stringify the array");
    assert_eq!(stored_output, &tool_output);
}

#[tokio::test]
async fn test_store_false_preserves_image_content_extensions() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture_bytes().await;
    let (gateway_url, _gateway) = spawn_gateway(test_state(&test_config(&llm_url)).await).await;
    // Typed normalization preserves extension fields on image content parts.
    let request_body = format!(
        r#"{{"model":"test","store":false,"stream":false,"input":[{{"type":"message","role":"user","content":[{{"type":"input_image","image_url":"{RED_PIXEL_PNG}","detail":"low","x_future_field":"kept"}},{{"type":"input_text","text":"stateless execution"}}]}}]}}"#
    );

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .header("Content-Type", "application/json")
        .body(request_body.clone())
        .send()
        .await
        .expect("stateless execution request");

    assert_eq!(response.status(), StatusCode::OK);
    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1);
    let forwarded: serde_json::Value = serde_json::from_slice(&requests[0]).unwrap();
    let original: serde_json::Value = serde_json::from_str(&request_body).unwrap();
    assert_eq!(forwarded["input"], original["input"]);
    assert_eq!(forwarded["store"], false);
}

#[tokio::test]
async fn test_http_text_only_model_still_forwards_images() {
    // The gateway preserves image content regardless of model capability and
    // supplies vLLM's required default image detail when the client omits it.
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let content = serde_json::json!([
        {"type": "input_text", "text": "text-only model"},
        image_part(RED_PIXEL_PNG, None)
    ]);

    post_response(
        &gateway_url,
        &serde_json::json!({
            "model": "text-only-model",
            "input": [{"type": "message", "role": "user", "content": content}],
            "store": true,
            "stream": false
        }),
    )
    .await;

    let requests = requests.lock().await;
    assert_eq!(requests[0]["model"], "text-only-model");
    let mut expected_content = content.clone();
    expected_content[1]["detail"] = "auto".into();
    assert_eq!(requests[0]["input"][0]["content"], expected_content);
}

async fn stored_row_counts(pool: &Arc<DbPool>) -> (i64, i64) {
    let responses = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM responses")
        .fetch_one(pool.as_ref())
        .await
        .expect("response count");
    let items = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM items")
        .fetch_one(pool.as_ref())
        .await
        .expect("item count");
    (responses, items)
}

/// Post a typed request that must be rejected before inference, returning the
/// error message once the upstream and storage are proven untouched.
async fn post_rejected_message_content(input: serde_json::Value, expected_path: &str, expected_type: &str) -> String {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .json(&serde_json::json!({"model": "test", "input": input, "store": true, "stream": false}))
        .send()
        .await
        .expect("response request");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response.json().await.expect("error JSON");
    assert_eq!(body["error"]["type"], "invalid_request_error", "{body}");
    let message = body["error"]["message"].as_str().expect("error message").to_owned();
    assert!(message.contains(expected_path), "{message}");
    assert!(message.contains(expected_type), "{message}");

    assert!(
        requests.lock().await.is_empty(),
        "a rejected message must never reach the upstream"
    );
    assert_eq!(
        stored_row_counts(&fixture.pool).await,
        (0, 0),
        "a rejected message must not be persisted, not even as a synthetic part"
    );
    message
}

#[tokio::test]
async fn test_http_unmodeled_content_part_is_rejected_not_dropped() {
    // A part the gateway cannot model is rejected instead of dropped: dropping
    // it would forward a message the client did not send, and would forward a
    // different message than the raw store=false path does for the same bytes.
    let message = post_rejected_message_content(
        serde_json::json!([{"type": "message", "role": "user", "content": [
            {"type": "input_text", "text": "before"},
            {"type": "input_audio", "audio_url": "https://example.com/clip.wav"},
            image_part(RED_PIXEL_PNG, None)
        ]}]),
        "input[0].content[1]",
        "`input_audio`",
    )
    .await;
    assert!(
        !message.contains("clip.wav"),
        "do not reflect part contents in the error: {message}"
    );
}

#[tokio::test]
async fn test_http_message_with_only_unmodeled_content_is_rejected() {
    post_rejected_message_content(
        serde_json::json!([{"type": "message", "role": "user", "content": [
            {"type": "input_audio", "audio_url": "https://example.com/clip.wav"}
        ]}]),
        "input[0].content[0]",
        "`input_audio`",
    )
    .await;
}

#[tokio::test]
async fn test_http_message_with_empty_content_is_rejected() {
    post_rejected_message_content(
        serde_json::json!([
            {"type": "message", "role": "user", "content": [image_part(RED_PIXEL_PNG, None)]},
            {"type": "message", "role": "user", "content": []}
        ]),
        "input[1].content",
        "at least one content part",
    )
    .await;
}

#[tokio::test]
async fn test_prompt_cache_retention_matches_stateless_and_stored_sse_execution() {
    let (llm_url, requests, llm) = spawn_tool_search_sse_sequence(vec![final_message_sse(); 2]).await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, gateway) = spawn_gateway(fixture.state.clone()).await;
    for store in [false, true] {
        let response = reqwest::Client::new()
            .post(format!("{gateway_url}/v1/responses"))
            .json(&serde_json::json!({
                "model": "test", "input": "hi", "prompt_cache_retention": "24h",
                "store": store, "stream": true
            }))
            .send()
            .await
            .expect("streaming response");
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response.headers()[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/event-stream")
        );
        let body = response.text().await.expect("complete SSE body");
        let events: Vec<serde_json::Value> = body
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .filter(|data| *data != "[DONE]")
            .map(|data| serde_json::from_str(data).expect("SSE JSON event"))
            .collect();
        assert_eq!(events.last().expect("terminal event")["type"], "response.completed");
    }
    let requests = requests.lock().await;
    assert_eq!(requests.len(), 2);
    for request in requests.iter() {
        assert_eq!(request["prompt_cache_retention"], "24h");
        assert_eq!(request["stream"], true);
    }
    gateway.abort();
    llm.abort();
}

#[tokio::test]
async fn test_prompt_cache_retention_matches_stateless_and_stored_continuation() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();
    let mut parent = None;
    for retention in ["in_memory", "24h"] {
        for store in [false, true] {
            let response = client
                .post(format!("{gateway_url}/v1/responses"))
                .json(&serde_json::json!({"model":"test","input":"parent context",
                    "prompt_cache_retention":retention,"store":store}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body: serde_json::Value = response.json().await.unwrap();
            if store {
                parent = Some(body["id"].as_str().unwrap().to_owned());
            }
        }
    }
    for retention in [
        None,
        Some(serde_json::Value::Null),
        Some(serde_json::json!("in_memory")),
    ] {
        let mut request = serde_json::json!({"model":"test","input":"continue",
            "previous_response_id":parent,"store":true});
        if let Some(retention) = retention {
            request["prompt_cache_retention"] = retention;
        }
        let response = client
            .post(format!("{gateway_url}/v1/responses"))
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let _: serde_json::Value = response.json().await.unwrap();
    }
    let requests = requests.lock().await;
    assert_eq!(requests.len(), 7);
    for (i, retention) in ["in_memory", "in_memory", "24h", "24h"].iter().enumerate() {
        assert_eq!(requests[i]["prompt_cache_retention"], *retention);
    }
    assert!(requests[4].get("prompt_cache_retention").is_none());
    assert!(requests[5].get("prompt_cache_retention").is_none());
    assert_eq!(requests[6]["prompt_cache_retention"], "in_memory");
    for request in &requests[4..] {
        assert_eq!(request["input"][0]["content"], "parent context");
        assert!(request.get("previous_response_id").is_none());
    }
}

#[tokio::test]
async fn test_prompt_cache_retention_validates_before_execution() {
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture().await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();
    for store in [false, true] {
        for value in [
            serde_json::json!("30m"),
            serde_json::json!(""),
            serde_json::json!(1),
            serde_json::json!(true),
            serde_json::json!([]),
            serde_json::json!({}),
        ] {
            let response = client
                .post(format!("{gateway_url}/v1/responses"))
                .json(&serde_json::json!({"model":"test","input":"hi",
                    "prompt_cache_retention":value,"store":store}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body: serde_json::Value = response.json().await.unwrap();
            assert!(body["error"]["message"].as_str().unwrap().contains("expected"));
        }
    }
    assert!(requests.lock().await.is_empty());
    for store in [false, true] {
        let response = client
            .post(format!("{gateway_url}/v1/responses"))
            .json(&serde_json::json!({"model":"test","input":"hi",
                "prompt_cache_retention":null,"store":store}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let _: serde_json::Value = response.json().await.unwrap();
    }
    let requests = requests.lock().await;
    assert_eq!(requests.len(), 2);
    assert!(requests[0].get("prompt_cache_retention").is_none());
    assert!(requests[1].get("prompt_cache_retention").is_none());
}

#[tokio::test]
async fn cache_usage_survives_http_json_sse_and_stored_retrieval() {
    for stream in [false, true] {
        for writes in [
            None,
            Some(serde_json::Value::Null),
            Some(serde_json::json!(0)),
            Some(serde_json::json!(7)),
        ] {
            let mut usage = serde_json::json!({"input_tokens":30,"output_tokens":4,"total_tokens":37,
                "input_tokens_details":{"cached_tokens":9},"output_tokens_details":{"reasoning_tokens":2}});
            if let Some(writes) = &writes {
                usage["input_tokens_details"]["cache_write_tokens"] = writes.clone();
            }
            let (llm_url, requests, _llm) = if stream {
                let sse = final_message_sse().replace("\"usage\":null", &format!("\"usage\":{usage}"));
                spawn_tool_search_sse_sequence(vec![sse; 2]).await
            } else {
                spawn_mock_vllm_json_capture_body(serde_json::json!({"id":"upstream","object":"response",
                    "created_at":0,"model":"test","status":"completed","output":[],"usage":usage}))
                .await
            };
            let fixture = storage_backed_state(&llm_url).await;
            let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
            let client = reqwest::Client::new();
            for store in [false, true] {
                let response = client
                    .post(format!("{gateway_url}/v1/responses"))
                    .json(&serde_json::json!({"model":"test","input":"hi","store":store,"stream":stream}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body = if stream {
                    response
                        .text()
                        .await
                        .unwrap()
                        .lines()
                        .filter_map(|line| line.strip_prefix("data:"))
                        .filter_map(|data| serde_json::from_str::<serde_json::Value>(data.trim()).ok())
                        .find(|event| event["type"] == "response.completed")
                        .unwrap()["response"]
                        .clone()
                } else {
                    response.json::<serde_json::Value>().await.unwrap()
                };
                let mut expected = usage.clone();
                if writes.as_ref().is_some_and(serde_json::Value::is_null) {
                    expected["input_tokens_details"]
                        .as_object_mut()
                        .unwrap()
                        .remove("cache_write_tokens");
                }
                assert_eq!(
                    body["usage"], expected,
                    "stream={stream}, store={store}, writes={writes:?}"
                );
                if store {
                    let stored: serde_json::Value = client
                        .get(format!("{gateway_url}/v1/responses/{}", body["id"].as_str().unwrap()))
                        .bearer_auth("test-key")
                        .send()
                        .await
                        .unwrap()
                        .json()
                        .await
                        .unwrap();
                    assert_eq!(stored["usage"], expected);
                }
            }
            assert_eq!(requests.lock().await.len(), 2, "retrieval must not run inference");
        }
    }
}

#[tokio::test]
async fn cache_usage_is_scoped_to_http_continuation_with_restored_history() {
    for stream in [false, true] {
        let parent_usage = serde_json::json!({"input_tokens":30,"output_tokens":4,"total_tokens":37,
            "input_tokens_details":{"cached_tokens":9,"cache_write_tokens":7},
            "output_tokens_details":{"reasoning_tokens":2}});
        let next_usage = serde_json::json!({"input_tokens":12,"output_tokens":1,"total_tokens":13,
            "input_tokens_details":{"cached_tokens":2},"output_tokens_details":{"reasoning_tokens":0}});
        let usages = [parent_usage, next_usage];
        let (llm_url, requests, _llm) = if stream {
            spawn_tool_search_sse_sequence(
                usages
                    .iter()
                    .enumerate()
                    .map(|(round, usage)| {
                        final_message_sse()
                            .replace("up_final", &format!("up_{round}"))
                            .replace("msg_final", &format!("msg_{round}"))
                            .replace("\"usage\":null", &format!("\"usage\":{usage}"))
                    })
                    .collect(),
            )
            .await
        } else {
            spawn_mock_vllm_json_capture_sequence(
                usages
                    .iter()
                    .map(|usage| {
                        serde_json::json!({"id":"upstream","object":"response","created_at":0,
                    "model":"test","status":"completed","output":[],"usage":usage})
                    })
                    .collect(),
            )
            .await
        };
        let fixture = storage_backed_state(&llm_url).await;
        let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
        let client = reqwest::Client::new();
        let mut previous = None;
        for (input, expected) in ["parent context", "continue"].into_iter().zip(usages) {
            let response = client
                .post(format!("{gateway_url}/v1/responses"))
                .json(&serde_json::json!({"model":"test","input":input,"store":true,
                    "stream":stream,"previous_response_id":previous}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = if stream {
                let text = response.text().await.unwrap();
                text.lines()
                    .filter_map(|line| line.strip_prefix("data:"))
                    .filter_map(|data| serde_json::from_str::<serde_json::Value>(data.trim()).ok())
                    .find(|event| event["type"] == "response.completed")
                    .unwrap_or_else(|| panic!("missing completion for {input}: {text}"))["response"]
                    .clone()
            } else {
                response.json::<serde_json::Value>().await.unwrap()
            };
            assert_eq!(body["usage"], expected, "stream={stream}, input={input}");
            let id = body["id"].as_str().unwrap();
            let stored: serde_json::Value = client
                .get(format!("{gateway_url}/v1/responses/{id}"))
                .bearer_auth("test-key")
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(stored["usage"], expected);
            previous = Some(id.to_owned());
        }
        let requests = requests.lock().await;
        assert_eq!(requests.len(), 2, "retrieval must not run inference");
        assert_eq!(requests[1]["input"][0]["content"], "parent context");
        assert!(requests[1].get("previous_response_id").is_none());
    }
}

/// Replays the recorded mixed-tool capture through the blocking HTTP transport. The client
/// sees the declarations it submitted on the terminal payload and on retrieval, while
/// inference keeps the lowered function schemas the capture recorded.
#[tokio::test]
async fn recorded_mixed_tool_capture_stays_public_over_http_json() {
    let capture = common::load_mixed_gateway_capture(false);
    let public_tools = common::mixed_capture_public_tools(&capture);
    let upstream: serde_json::Value =
        serde_json::from_str(&common::mixed_capture_upstream_fixture(&capture)).expect("recorded body is JSON");
    let (llm_url, requests, _llm) = spawn_mock_vllm_json_capture_sequence(vec![upstream]).await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("test-key")
        .json(&common::mixed_capture_client_request(&capture))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await.unwrap();
    common::assert_public_mixed_tools(&body, &public_tools, "terminal payload");
    common::assert_recorded_mixed_output_kinds(&body, &capture, "terminal payload");

    let id = body["id"].as_str().expect("response id");
    let stored: serde_json::Value = client
        .get(format!("{gateway_url}/v1/responses/{id}"))
        .bearer_auth("test-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stored, body, "retrieval returns the stored response");
    common::assert_public_mixed_tools(&stored, &public_tools, "stored response");

    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1, "the replayed turn runs one inference round");
    common::assert_lowered_mixed_upstream(&requests[0]);
}

/// Replays the same capture through the SSE transport: every lifecycle snapshot that carries
/// a `response` object reports the submitted declarations, including the terminal frame that
/// omits them, and retrieval returns them too.
#[tokio::test]
async fn recorded_mixed_tool_capture_stays_public_over_http_sse() {
    let capture = common::load_mixed_gateway_capture(true);
    let public_tools = common::mixed_capture_public_tools(&capture);
    let upstream = common::mixed_capture_upstream_fixture(&capture);
    let (llm_url, requests, _llm) = spawn_tool_search_sse_sequence(vec![upstream]).await;
    let fixture = storage_backed_state(&llm_url).await;
    let (gateway_url, _gateway) = spawn_gateway(fixture.state.clone()).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("test-key")
        .json(&common::mixed_capture_client_request(&capture))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let events = sse_events(&response.text().await.unwrap());

    let lifecycle: Vec<&str> = events
        .iter()
        .filter(|event| event.get("response").is_some())
        .filter_map(|event| event["type"].as_str())
        .collect();
    assert_eq!(
        lifecycle,
        ["response.created", "response.in_progress", "response.completed"],
        "the replay covers the three lifecycle snapshots"
    );
    for event in &events {
        if let Some(terminal) = event.get("response") {
            common::assert_public_mixed_tools(terminal, &public_tools, event["type"].as_str().unwrap_or_default());
        }
    }

    let terminal = events
        .iter()
        .find(|event| event["type"] == "response.completed")
        .expect("completed snapshot");
    common::assert_recorded_mixed_output_kinds(&terminal["response"], &capture, "terminal snapshot");
    let id = terminal["response"]["id"].as_str().expect("response id");
    let stored: serde_json::Value = client
        .get(format!("{gateway_url}/v1/responses/{id}"))
        .bearer_auth("test-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    common::assert_public_mixed_tools(&stored, &public_tools, "stored response");

    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1, "the replayed turn runs one inference round");
    common::assert_lowered_mixed_upstream(&requests[0]);
}
