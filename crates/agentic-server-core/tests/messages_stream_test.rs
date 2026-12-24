//! Acceptance test for the streaming Messages-native gateway tool loop (#115).
//!
//! Drives `run_messages_stream` against a mock vLLM `/v1/messages` that replays
//! the recorded #123 **streaming** cassette (turn 0 streams a `web_search`
//! `tool_use`; turn 1 streams the final text) as `text/event-stream`, plus a
//! mock You.com backend. Asserts the client sees ONE logical message
//! (`message_start`/`message_stop` once), the gateway `tool_use` is suppressed,
//! block indices stay contiguous across rounds, and no raw per-round terminal
//! leaks.

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use agentic_core::executor::{
    BoxStream, ConversationHandler, ExecutionContext, MessagesUpstream, ResponseHandler, run_messages_stream,
};
use agentic_core::storage::{ConversationStore, ResponseStore};
use agentic_core::test_support::TestContext;
use agentic_core::tool::messages::{GatewayToolMap, UpstreamServerTools};
use agentic_core::tool::registry_tools;
use agentic_core::tool::{ToolRegistry, WebSearchHandler};
use agentic_core::types::messages::ToolParam;
use agentic_core::types::messages::tool_seam::NATIVE_WEB_SEARCH_VERSIONS;
use axum::extract::State;
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::StreamExt;
use http::StatusCode;
use serde_json::Value;
use tokio::net::TcpListener;

mod messages_round_cases;
mod support;

/// Withhold the upstream terminal: public text must still arrive, and dropping
/// the client stream must not leave a detached producer that can execute tools.
#[tokio::test]
async fn streamed_text_is_live_and_cancellation_before_terminal_never_dispatches() {
    for complete in [false, true] {
        let case = messages_round_cases::cases()
            .into_iter()
            .find(|case| case.label == "search")
            .unwrap();
        let first = messages_round_cases::stream(&case.message());
        let terminal = first.find("event: message_delta").unwrap();
        let prefix = first[..terminal].to_owned();
        let tail = first[terminal..].to_owned();
        let final_stream = messages_round_cases::stream(&messages_round_cases::final_message());
        let (release, gate) = tokio::sync::oneshot::channel::<()>();
        let gate = Arc::new(tokio::sync::Mutex::new(Some(gate)));
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let app = Router::new().route(
            "/v1/messages",
            post(move || {
                let gate = Arc::clone(&gate);
                let calls = Arc::clone(&calls);
                let prefix = prefix.clone();
                let tail = tail.clone();
                let final_stream = final_stream.clone();
                async move {
                    let body = if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        let receiver = gate.lock().await.take().unwrap();
                        axum::body::Body::from_stream(async_stream::stream! {
                            yield Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(prefix));
                            if receiver.await.is_ok() {
                                yield Ok(axum::body::Bytes::from(tail));
                            }
                        })
                    } else {
                        axum::body::Body::from(final_stream)
                    };
                    Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(body)
                        .unwrap()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let (search_url, captured, _search) = spawn_recording_search().await;
        let exec_ctx = build_exec_ctx(&url, &search_url).await;
        let request = case.request(true);
        let tools = serde_json::from_value(request["tools"].clone()).unwrap();
        let mut declarations = registry_tools(
            Some(&tools),
            &GatewayToolMap::default(),
            &UpstreamServerTools::default(),
            &[],
        )
        .expect("valid declarations");
        let mut executors = exec_ctx.gateway_executors.clone();
        let registry = Arc::new(
            ToolRegistry::build_with_handlers(&mut declarations, &mut executors)
                .await
                .unwrap(),
        );
        let mut stream = run_test_messages_stream(request, registry, exec_ctx).await;
        let prefix = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut received = String::new();
            while !received.contains("preface") {
                received.push_str(&stream.next().await.expect("live frame"));
            }
            received
        })
        .await
        .expect("text arrives while terminal is withheld");
        assert!(!prefix.contains("event: message_stop"));
        assert!(captured.lock().unwrap().is_empty());
        if complete {
            release.send(()).unwrap();
            let rest = stream.collect::<Vec<_>>().await.join("");
            assert!(rest.contains("done"));
            assert_eq!(captured.lock().unwrap().len(), 1);
            assert_eq!(observed.load(Ordering::SeqCst), 2);
        } else {
            drop(stream);
            let _ = release.send(());
            assert!(captured.lock().unwrap().is_empty());
            assert_eq!(observed.load(Ordering::SeqCst), 1);
        }
        server.abort();
        let _ = server.await;
    }
}

#[tokio::test]
async fn streamed_round_decisions_preserve_execution_history_and_terminal_policy() {
    for mut case in messages_round_cases::cases() {
        case.content
            .insert(0, serde_json::json!({"type":"text", "text":"proof", "citations":[{}]}));
        let streams = vec![
            messages_round_cases::stream(&case.message()),
            messages_round_cases::stream(&messages_round_cases::final_message()),
        ];
        let (vllm_url, upstream, _v) = spawn_mock_vllm_stream(streams).await;
        let (search_url, captured, _s) = spawn_recording_search().await;
        let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
        let request = case.request(true);
        let registry = registry_for(&request, &exec_ctx).await;
        let sse = run_test_messages_stream(request, registry, Arc::clone(&exec_ctx))
            .await
            .collect::<Vec<_>>()
            .await
            .join("");
        assert_eq!(
            upstream.calls.load(Ordering::SeqCst),
            1 + case.searches,
            "{}",
            case.label
        );
        let searches = captured.lock().unwrap().clone();
        assert_eq!(searches.len(), case.searches, "{}", case.label);
        let events: Vec<Value> = sse
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        assert_eq!(
            events.iter().filter(|event| event["type"] == "message_start").count(),
            1,
            "{}",
            case.label
        );
        assert_eq!(
            events.iter().filter(|event| event["type"] == "message_stop").count(),
            1,
            "{}",
            case.label
        );
        let terminals: Vec<_> = events.iter().filter(|event| event["type"] == "message_delta").collect();
        assert_eq!(terminals.len(), 1, "{}", case.label);
        assert_eq!(
            terminals[0]["delta"]["stop_reason"].as_str(),
            case.visible_stop,
            "{}",
            case.label
        );
        let starts: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "content_block_start")
            .collect();
        for (index, event) in starts.iter().enumerate() {
            assert_eq!(event["index"], index, "{}", case.label);
        }
        assert!(
            !starts
                .iter()
                .any(|event| event["content_block"]["name"] == "web_search"),
            "{}",
            case.label
        );
        assert_eq!(
            starts.iter().any(|event| event["content_block"]["id"] == "c1"),
            case.client,
            "{}",
            case.label
        );
        if case.searches == 1 {
            assert!(
                searches[0]
                    .iter()
                    .any(|(key, value)| key == "query" && value == "rust \"你好\"\nrelease"),
                "{}",
                case.label
            );
            let requests = upstream.requests.lock().await;
            assert_eq!(
                requests[1]["messages"][1]["content"],
                serde_json::json!(case.content),
                "{}",
                case.label
            );
            assert_eq!(
                requests[1]["messages"][2]["content"][0]["tool_use_id"], "g1",
                "{}",
                case.label
            );
            assert_eq!(terminals[0]["usage"]["input_tokens"], 12, "{}", case.label);
            assert_eq!(terminals[0]["usage"]["output_tokens"], 5, "{}", case.label);
        }
    }
}

const CASSETTE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/cassettes/messages/messages-web-search-Qwen-Qwen3-30B-A3B-FP8-streaming.yaml"
);

const MULTIROUND: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/cassettes/messages_multiround/multiround-web-search-qwen3-streaming.yaml"
);
const CLAUDE_CODE_CACHE_CONTROL_REQUEST: &str = include_str!("fixtures/claude-code-cache-control-request.json");

/// Load each streaming turn's SSE body (the raw event-stream text) from the cassette.
fn cassette_turn_streams() -> Vec<String> {
    streams_at(CASSETTE)
}

fn streams_at(path: &str) -> Vec<String> {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    let doc: Value = serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("parse {path}: {e}"));
    doc["turns"]
        .as_array()
        .expect("turns")
        .iter()
        .map(|t| {
            let mut body = t["response"]["sse"]
                .as_array()
                .expect("sse array")
                .iter()
                .map(|l| l.as_str().unwrap_or_default())
                .collect::<String>();
            if !body.contains("data: [DONE]") {
                body.push_str("data: [DONE]\n\n");
            }
            body
        })
        .collect()
}

#[derive(Clone)]
struct UpstreamState {
    streams: Arc<Vec<String>>,
    calls: Arc<AtomicUsize>,
    requests: Arc<tokio::sync::Mutex<Vec<Value>>>,
}

async fn spawn_mock_vllm_stream(streams: Vec<String>) -> (String, UpstreamState, tokio::task::JoinHandle<()>) {
    let state = UpstreamState {
        streams: Arc::new(streams),
        calls: Arc::new(AtomicUsize::new(0)),
        requests: Arc::new(tokio::sync::Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .route(
            "/v1/messages",
            post(
                |State(st): State<UpstreamState>, Json(request): Json<Value>| async move {
                    let n = st.calls.fetch_add(1, Ordering::SeqCst);
                    st.requests.lock().await.push(request);
                    let body = st.streams.get(n).cloned().unwrap_or_default();
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(body))
                        .unwrap()
                        .into_response()
                },
            ),
        )
        .with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    (format!("http://{addr}"), state, handle)
}

async fn spawn_mock_vllm_stream_then_error(
    first_stream: String,
    error_body: &'static str,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let route_calls = Arc::clone(&calls);
    let app = Router::new().route(
        "/v1/messages",
        post(move |_body: axum::body::Bytes| {
            let n = route_calls.fetch_add(1, Ordering::SeqCst);
            let first_stream = first_stream.clone();
            async move {
                if n == 0 {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(first_stream))
                        .unwrap()
                        .into_response()
                } else {
                    Response::builder()
                        .status(StatusCode::BAD_REQUEST)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(error_body))
                        .unwrap()
                        .into_response()
                }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    (format!("http://{addr}"), calls, handle)
}

async fn spawn_mock_search() -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new().route(
        "/v1/search",
        get(|| async move {
            Json(serde_json::json!({
                "results": {"web": [{"url": "https://www.rust-lang.org/", "title": "Rust",
                    "description": "d", "snippets": ["Rust 1.89.0 is the latest stable release."]}], "news": []},
                "metadata": {"query": "q", "search_uuid": "s1", "latency": 0.1}
            }))
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    (format!("http://{addr}"), handle)
}

async fn build_exec_ctx(vllm_url: &str, search_url: &str) -> Arc<ExecutionContext> {
    let pool = support::setup_pool().await;
    let conv = ConversationHandler::new(ConversationStore::new(Arc::clone(&pool)));
    let resp = ResponseHandler::new(ResponseStore::new(pool));
    let client = Arc::new(reqwest::Client::new());
    Arc::new(
        TestContext::new(vllm_url.to_owned())
            .handlers(conv, resp)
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

/// Build the tool registry for a request's declarations with the default
/// upstream-server-tool policy; shared by the multi-case streaming tests.
async fn registry_for(request: &Value, exec_ctx: &ExecutionContext) -> Arc<ToolRegistry> {
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let mut declarations = registry_tools(
        Some(&tools),
        &GatewayToolMap::default(),
        &UpstreamServerTools::default(),
        &[],
    )
    .expect("valid declarations");
    let mut executors = exec_ctx.gateway_executors.clone();
    Arc::new(
        ToolRegistry::build_with_handlers(&mut declarations, &mut executors)
            .await
            .unwrap(),
    )
}

async fn run_test_messages_stream(
    request: Value,
    registry: Arc<ToolRegistry>,
    exec_ctx: Arc<ExecutionContext>,
) -> BoxStream {
    let upstream = MessagesUpstream::new(&exec_ctx.llm_base_url, None, reqwest::header::HeaderMap::new());
    let ctx = agentic_core::test_support::messages_context(request).expect("request context");
    run_messages_stream(ctx, registry, exec_ctx, upstream)
        .await
        .map(|response| response.body)
        .unwrap()
}

#[tokio::test]
async fn messages_stream_presents_one_message_and_hides_gateway_tool() {
    assert_messages_stream_presents_one_message(cassette_turn_streams()).await;
}

#[tokio::test]
async fn messages_stream_accepts_unspaced_sse_data_through_gateway_tool_rounds() {
    let streams = cassette_turn_streams()
        .into_iter()
        .map(|body| {
            body.split_inclusive('\n')
                .map(|line| {
                    line.strip_prefix("data: ")
                        .map_or_else(|| line.to_owned(), |data| format!("data:{data}"))
                })
                .collect()
        })
        .collect();
    assert_messages_stream_presents_one_message(streams).await;
}

async fn assert_messages_stream_presents_one_message(streams: Vec<String>) -> String {
    let (vllm_url, upstream, vllm) = spawn_mock_vllm_stream(streams).await;
    let (search_url, search) = spawn_mock_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;

    let request = serde_json::json!({
        "model": "qwen3", "max_tokens": 1024, "stream": true,
        "messages": [{"role": "user", "content": "What is the latest stable Rust release? Use web_search."}],
        "tools": [{"name": "web_search", "description": "s",
            "input_schema": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}}]
    });
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let mut registry_tool_params = registry_tools(
        Some(&tools),
        &GatewayToolMap::default(),
        &UpstreamServerTools::default(),
        &[],
    )
    .expect("valid declarations");
    let mut gateway_executors = exec_ctx.gateway_executors.clone();
    let registry = Arc::new(
        ToolRegistry::build_with_handlers(&mut registry_tool_params, &mut gateway_executors)
            .await
            .unwrap(),
    );

    let stream = run_test_messages_stream(request, registry, Arc::clone(&exec_ctx)).await;
    let chunks: Vec<String> = stream.collect().await;
    let sse = chunks.join("");
    vllm.abort();
    search.abort();
    let _ = tokio::join!(vllm, search);

    // Two upstream rounds ran (tool round + final).
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "one tool round + one final round"
    );
    let requests = upstream.requests.lock().await;
    let tool_output = &requests[1]["messages"].as_array().unwrap().last().unwrap()["content"][0];
    assert_eq!(tool_output["type"], "tool_result");
    assert_ne!(
        tool_output["is_error"], true,
        "gateway search must succeed: {tool_output}"
    );
    assert!(
        tool_output["content"]
            .to_string()
            .contains("https://www.rust-lang.org/")
    );

    // Exactly one logical message lifecycle.
    assert_eq!(
        sse.matches("event: message_start").count(),
        1,
        "one message_start: {sse:?}"
    );
    assert_eq!(sse.matches("event: message_stop").count(), 1, "one message_stop");
    assert_eq!(
        sse.matches("event: message_delta").count(),
        1,
        "one terminal message_delta (intermediate suppressed)"
    );

    // Gateway tool_use suppressed — no tool_use content block surfaces.
    assert!(
        !sse.contains(r#""type":"tool_use""#),
        "gateway tool_use must be hidden from the client stream"
    );

    // Final terminal is end_turn (not the intermediate tool_use).
    assert!(sse.contains(r#""stop_reason":"end_turn""#), "terminal is end_turn");

    // Block indices contiguous across rounds (no reset/collision): parse every
    // content_block_start index and assert 0..N with no dup.
    let mut indices: Vec<u64> = Vec::new();
    for line in sse.lines() {
        if let Some(d) = line.strip_prefix("data: ")
            && let Ok(ev) = serde_json::from_str::<Value>(d)
            && ev["type"] == "content_block_start"
        {
            indices.push(ev["index"].as_u64().expect("index"));
        }
    }
    assert!(!indices.is_empty(), "some blocks surfaced");
    assert_eq!(
        indices,
        (0..indices.len() as u64).collect::<Vec<_>>(),
        "surfaced block indices contiguous across rounds: {indices:?}"
    );
    sse
}

#[tokio::test]
async fn messages_stream_preserves_error_event_after_gateway_tool_round() {
    let error_body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad second round"}}"#;
    let first_stream = cassette_turn_streams().remove(0);
    let (vllm_url, calls, _v) = spawn_mock_vllm_stream_then_error(first_stream, error_body).await;
    let (search_url, _s) = spawn_mock_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
    let request = serde_json::json!({
        "model": "qwen3", "max_tokens": 1024, "stream": true,
        "messages": [{"role": "user", "content": "Use web_search."}],
        "tools": [{"name": "web_search", "description": "s", "input_schema": {"type": "object"}}]
    });
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let mut registry_tool_params = registry_tools(
        Some(&tools),
        &GatewayToolMap::default(),
        &UpstreamServerTools::default(),
        &[],
    )
    .expect("valid declarations");
    let mut gateway_executors = exec_ctx.gateway_executors.clone();
    let registry = Arc::new(
        ToolRegistry::build_with_handlers(&mut registry_tool_params, &mut gateway_executors)
            .await
            .unwrap(),
    );

    let stream = run_test_messages_stream(request, registry, Arc::clone(&exec_ctx)).await;
    let sse = stream.collect::<Vec<_>>().await.join("");

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(
        sse.contains(&format!("event: error\ndata: {error_body}\n\n")),
        "the original Anthropic error object should survive as the SSE error event: {sse}"
    );
}

#[tokio::test]
async fn messages_stream_forwards_upstream_sse_error_and_stops() {
    let error = r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
    let upstream_stream = format!(
        "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"m\"}}}}\n\n\
         event: error\ndata: {error}\n\n\
         event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n\
         data: [DONE]\n\n"
    );
    let (vllm_url, upstream, _v) = spawn_mock_vllm_stream(vec![upstream_stream]).await;
    let (search_url, _s) = spawn_mock_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
    let request = serde_json::json!({
        "model": "qwen3", "max_tokens": 1024, "stream": true,
        "messages": [{"role": "user", "content": "Use web_search."}],
        "tools": [{"name": "web_search", "description": "s", "input_schema": {"type": "object"}}]
    });
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let mut registry_tool_params = registry_tools(
        Some(&tools),
        &GatewayToolMap::default(),
        &UpstreamServerTools::default(),
        &[],
    )
    .expect("valid declarations");
    let mut gateway_executors = exec_ctx.gateway_executors.clone();
    let registry = Arc::new(
        ToolRegistry::build_with_handlers(&mut registry_tool_params, &mut gateway_executors)
            .await
            .unwrap(),
    );

    let stream = run_test_messages_stream(request, registry, Arc::clone(&exec_ctx)).await;
    let sse = stream.collect::<Vec<_>>().await.join("");

    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
    assert!(sse.contains("event: error"), "error event missing: {sse}");
    assert!(
        sse.contains(r#""type":"overloaded_error""#),
        "upstream error payload missing: {sse}"
    );
    assert!(
        !sse.contains("event: message_stop"),
        "an error must terminate without message_stop: {sse}"
    );
}

// Multi-round streaming: replay the live-recorded multi-round streaming cassette
// and assert the same single-lifecycle / contiguous-index / hidden-tool
// invariants hold across a tool round + a final round.
/// Streaming parity for `messages_loop_hides_a_gateway_call_on_a_terminal_round`:
/// a truncated round suppresses the gateway `tool_use` and keeps one lifecycle.
#[tokio::test]
async fn messages_stream_hides_a_gateway_call_on_a_terminal_round() {
    let truncated = [
        r#"{"type":"message_start","message":{"id":"m","type":"message","role":"assistant","model":"qwen3","content":[],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":0}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Let me look that up."}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t1","name":"web_search","input":{}}}"#,
        r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"ru"}}"#,
        r#"{"type":"content_block_stop","index":1}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":4}}"#,
        r#"{"type":"message_stop"}"#,
    ]
    .map(|event| format!("data: {event}\n\n"))
    .join("");

    let (vllm_url, upstream, _v) = spawn_mock_vllm_stream(vec![truncated]).await;
    let (search_url, _s) = spawn_mock_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
    let request = serde_json::json!({
        "model": "qwen3", "max_tokens": 1024, "stream": true,
        "messages": [{"role": "user", "content": "What is the latest stable Rust release?"}],
        "tools": [{"type": "web_search_20250305", "name": "web_search"}]
    });
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let mut params = registry_tools(
        Some(&tools),
        &GatewayToolMap::default(),
        &UpstreamServerTools::default(),
        &[],
    )
    .expect("valid declarations");
    let mut executors = exec_ctx.gateway_executors.clone();
    let registry = Arc::new(
        ToolRegistry::build_with_handlers(&mut params, &mut executors)
            .await
            .unwrap(),
    );

    let sse = run_test_messages_stream(request, registry, Arc::clone(&exec_ctx))
        .await
        .collect::<Vec<_>>()
        .await
        .join("");

    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        1,
        "the truncated round is terminal, so no second round runs"
    );
    assert!(
        !sse.contains(r#""type":"tool_use""#),
        "gateway tool_use surfaced in the client stream:\n{sse}"
    );
    assert!(sse.contains("Let me look that up."), "visible text survives:\n{sse}");
    assert!(
        sse.contains(r#""stop_reason":"max_tokens""#),
        "terminal reason preserved:\n{sse}"
    );
    for kind in ["message_start", "message_delta", "message_stop"] {
        assert_eq!(sse.matches(&format!("event: {kind}")).count(), 1, "one {kind}");
    }
}

/// Mock search backend that records each request's query parameters.
async fn spawn_recording_search() -> (
    String,
    Arc<std::sync::Mutex<Vec<Vec<(String, String)>>>>,
    tokio::task::JoinHandle<()>,
) {
    let searches = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&searches);
    let app = Router::new().route(
        "/v1/search",
        get(move |uri: Uri| {
            let params = url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
                .into_owned()
                .collect();
            recorded.lock().unwrap().push(params);
            async {
                Json(
                    serde_json::json!({"results": {"web": [{"url": "https://www.rust-lang.org/", "title": "Rust",
                    "description": "d", "snippets": ["Rust 1.89.0 is the latest stable release."]}], "news": []}}),
                )
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    (format!("http://{addr}"), searches, handle)
}

/// Streaming half of the JSON loop's
/// `every_native_web_search_version_runs_as_the_basic_search` (#419).
#[tokio::test]
async fn every_native_web_search_version_streams_as_the_basic_search() {
    let mut upstream_tools = Vec::new();
    for version in NATIVE_WEB_SEARCH_VERSIONS {
        let tool_type = version.type_name;
        for (domain_field, backend_field) in [
            ("allowed_domains", "include_domains"),
            ("blocked_domains", "exclude_domains"),
        ] {
            let streams = vec![
                round_stream(&[("t1", serde_json::json!({"query": "rust release"}))]),
                round_stream(&[]),
            ];
            let (vllm_url, upstream, _v) = spawn_mock_vllm_stream(streams).await;
            let (search_url, searches, _s) = spawn_recording_search().await;
            let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
            let mut tool = serde_json::json!({
                "type": tool_type,
                "name": "web_search",
                "allowed_callers": ["direct"],
                "user_location": {"type": "approximate", "country": "ca"}
            });
            tool[domain_field] = serde_json::json!(["rust-lang.org"]);
            if version.response_inclusion {
                tool["response_inclusion"] = "full".into();
            }
            let request = serde_json::json!({
                "model": "qwen3", "max_tokens": 1024, "stream": true,
                "messages": [{"role": "user", "content": "Search Rust's official site."}],
                "tools": [tool]
            });
            let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
            let mut params = registry_tools(
                Some(&tools),
                &GatewayToolMap::default(),
                &UpstreamServerTools::default(),
                &[],
            )
            .expect("valid declarations");
            let mut executors = exec_ctx.gateway_executors.clone();
            let registry = Arc::new(
                ToolRegistry::build_with_handlers(&mut params, &mut executors)
                    .await
                    .unwrap(),
            );

            let sse = run_test_messages_stream(request, registry, Arc::clone(&exec_ctx))
                .await
                .collect::<Vec<_>>()
                .await
                .join("");

            assert_eq!(upstream.calls.load(Ordering::SeqCst), 2, "{tool_type}");
            let received = searches.lock().unwrap().clone();
            let [search] = received.as_slice() else {
                panic!("{tool_type}: expected one search, got {received:?}");
            };
            let param = |key: &str| {
                search
                    .iter()
                    .find(|(name, _)| name == key)
                    .map(|(_, value)| value.as_str())
            };
            assert_eq!(param(backend_field), Some("rust-lang.org"), "{tool_type}: {search:?}");
            assert_eq!(param("country"), Some("CA"), "{tool_type}: {search:?}");
            assert!(sse.contains("Done."), "{tool_type}: final answer streams:\n{sse}");
            assert!(
                !sse.contains(r#""type":"tool_use""#),
                "{tool_type}: gateway tool_use surfaced:\n{sse}"
            );
            for kind in ["message_start", "message_delta", "message_stop"] {
                assert_eq!(
                    sse.matches(&format!("event: {kind}")).count(),
                    1,
                    "{tool_type}: one {kind}"
                );
            }
            upstream_tools.push(upstream.requests.lock().await[0]["tools"].clone());
        }
    }
    assert!(
        upstream_tools.windows(2).all(|pair| pair[0] == pair[1]),
        "every version reaches the upstream as the same function tool: {upstream_tools:?}"
    );
}

/// Mirrors `MAX_MESSAGES_TOOL_CALLS_PER_ROUND` in
/// `executor/messages_stream/ingestion.rs`; the integration test cannot import
/// the `pub(super)` constant, so keep the two values in sync.
const TOOL_CALLS_PER_ROUND: usize = 128;

/// A synthetic round that starts `count` gateway `tool_use` blocks. The
/// handler must stop at the block that crosses the per-round limit. No model
/// is asked to emit 129 calls, so only the boundary round is synthetic.
fn over_limit_round_stream(count: usize) -> String {
    let mut body = String::new();
    write!(
        body,
        "data: {}\n\n",
        serde_json::json!({"type":"message_start","message":{"id":"m","type":"message","role":"assistant","model":"qwen3","content":[],"stop_reason":null,"usage":{"input_tokens":5,"output_tokens":0}}})
    )
    .unwrap();
    for index in 0..count {
        write!(
            body,
            "data: {}\n\n",
            serde_json::json!({"type":"content_block_start","index":index,
                "content_block":{"type":"tool_use","id":format!("call_{index}"),
                    "name":"web_search","input":{}}})
        )
        .unwrap();
        write!(
            body,
            "data: {}\n\n",
            serde_json::json!({"type":"content_block_delta","index":index,
                "delta":{"type":"input_json_delta","partial_json":format!(r#"{{"query":"q{index}"}}"#)}})
        )
        .unwrap();
        write!(
            body,
            "data: {}\n\n",
            serde_json::json!({"type":"content_block_stop","index":index})
        )
        .unwrap();
    }
    body
}

/// One upstream SSE round whose assistant turn is the gateway calls `calls`
/// (`tool_use` id and input), or the final answer when there are none.
fn round_stream(calls: &[(&str, Value)]) -> String {
    let mut events = vec![serde_json::json!({"type":"message_start", "message":{
        "id":"m", "type":"message", "role":"assistant", "model":"qwen3", "content":[],
        "stop_reason":null, "usage":{"input_tokens":5, "output_tokens":0}}})];
    for (index, (id, input)) in calls.iter().enumerate() {
        events.extend([
            serde_json::json!({"type":"content_block_start", "index":index,
                "content_block":{"type":"tool_use", "id":id, "name":"web_search", "input":{}}}),
            serde_json::json!({"type":"content_block_delta", "index":index,
                "delta":{"type":"input_json_delta", "partial_json":input.to_string()}}),
            serde_json::json!({"type":"content_block_stop", "index":index}),
        ]);
    }
    if calls.is_empty() {
        events.extend([
            serde_json::json!({"type":"content_block_start", "index":0, "content_block":{"type":"text", "text":""}}),
            serde_json::json!({"type":"content_block_delta", "index":0, "delta":{"type":"text_delta", "text":"Done."}}),
            serde_json::json!({"type":"content_block_stop", "index":0}),
        ]);
    }
    events.extend([
        serde_json::json!({"type":"message_delta", "usage":{"output_tokens":3},
            "delta":{"stop_reason":if calls.is_empty() { "end_turn" } else { "tool_use" }}}),
        serde_json::json!({"type":"message_stop"}),
    ]);
    events.iter().fold(String::new(), |mut body, event| {
        write!(body, "data: {event}\n\n").unwrap();
        body
    })
}

/// Streaming half of the JSON loop's native web-search budget tests. Returns the
/// queries the search backend received, sorted, and for every tool round the
/// error text of each fed-back result (`None` for a search that ran).
async fn streamed_search_outcomes(
    max_uses: Option<u64>,
    turns: &[Vec<(&str, Value)>],
) -> (Vec<String>, Vec<Vec<Option<String>>>) {
    let mut streams: Vec<String> = turns.iter().map(|calls| round_stream(calls)).collect();
    streams.push(round_stream(&[]));
    let (vllm_url, upstream, _v) = spawn_mock_vllm_stream(streams).await;
    let searched = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&searched);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let search_url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/v1/search",
        get(move |uri: Uri| {
            let query = url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
                .find(|(key, _)| key == "query")
                .map(|(_, value)| value.into_owned())
                .expect("query");
            recorded.lock().unwrap().push(query);
            async { Json(serde_json::json!({"results":{"web":[],"news":[]}})) }
        }),
    );
    let _search = tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
    let mut request = serde_json::json!({
        "model": "qwen3", "max_tokens": 1024, "stream": true,
        "messages": [{"role": "user", "content": "Search."}],
        "tools": [{"type": "web_search_20250305", "name": "web_search"}]
    });
    if let Some(max_uses) = max_uses {
        request["tools"][0]["max_uses"] = max_uses.into();
    }
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let mut params = registry_tools(
        Some(&tools),
        &GatewayToolMap::default(),
        &UpstreamServerTools::default(),
        &[],
    )
    .expect("valid declarations");
    let mut executors = exec_ctx.gateway_executors.clone();
    let registry = Arc::new(
        ToolRegistry::build_with_handlers(&mut params, &mut executors)
            .await
            .unwrap(),
    );

    let sse = run_test_messages_stream(request, registry, Arc::clone(&exec_ctx))
        .await
        .collect::<Vec<_>>()
        .await
        .join("");
    assert!(sse.contains("Done."), "final answer reaches the client:\n{sse}");
    assert!(!sse.contains("event: error"), "the turn completes:\n{sse}");
    assert!(
        !sse.contains(r#""type":"tool_use""#),
        "gateway calls stay hidden:\n{sse}"
    );
    for kind in ["message_start", "message_delta", "message_stop"] {
        assert_eq!(sse.matches(&format!("event: {kind}")).count(), 1, "one {kind}");
    }

    let mut searched = searched.lock().unwrap().clone();
    searched.sort();
    let requests = upstream.requests.lock().await;
    assert_eq!(
        requests.len(),
        turns.len() + 1,
        "one inference follows every tool round"
    );
    let outcomes = requests[1..]
        .iter()
        .map(|request| {
            request["messages"]
                .as_array()
                .and_then(|messages| messages.last())
                .and_then(|message| message["content"].as_array())
                .expect("tool results fed back")
                .iter()
                .map(|result| {
                    result["is_error"]
                        .as_bool()
                        .expect("is_error")
                        .then(|| result["content"].as_str().expect("error text").to_owned())
                })
                .collect()
        })
        .collect();
    (searched, outcomes)
}

const MAX_USES_EXCEEDED: &str = "web_search max_uses exceeded; search was not run";
/// A native search whose arguments do not parse is answered without running.
const INVALID_SEARCH_INPUT: &str = "web_search input was invalid; search was not run";

/// `max_uses` limits the searches performed on the streaming path too: a
/// batched call is charged for every query and refused whole when the budget
/// cannot cover it, while a later call that fits still runs.
#[tokio::test]
async fn messages_stream_max_uses_counts_every_batched_query() {
    let (searched, outcomes) = streamed_search_outcomes(
        Some(2),
        &[
            vec![
                ("t1", serde_json::json!({"queries": ["a one", "a two", "a three"]})),
                ("t2", serde_json::json!({"query": "b one"})),
                ("t3", serde_json::json!({"queries": ["c one", "c two"]})),
            ],
            vec![("t4", serde_json::json!({"query": "d one"}))],
            vec![("t5", serde_json::json!({"query": "e one"}))],
        ],
    )
    .await;

    assert_eq!(searched, ["b one", "d one"], "max_uses=2 allows exactly two searches");
    let exceeded = Some(MAX_USES_EXCEEDED.to_owned());
    assert_eq!(
        outcomes,
        [
            vec![exceeded.clone(), None, exceeded.clone()],
            vec![None],
            vec![exceeded]
        ]
    );
}

/// The streaming path had no `max_uses` coverage: one search per call is
/// limited exactly as on the JSON path.
#[tokio::test]
async fn messages_stream_enforces_max_uses() {
    let (searched, outcomes) = streamed_search_outcomes(
        Some(1),
        &[vec![
            ("t1", serde_json::json!({"query": "rust one"})),
            ("t2", serde_json::json!({"query": "rust two"})),
        ]],
    )
    .await;
    assert_eq!(searched, ["rust one"]);
    assert_eq!(outcomes, [vec![None, Some(MAX_USES_EXCEEDED.to_owned())]]);
}

/// A call with malformed arguments performs no search, so it must not use up
/// the budget of one that can run.
#[tokio::test]
async fn messages_stream_malformed_calls_do_not_use_the_budget() {
    let (searched, outcomes) = streamed_search_outcomes(
        Some(1),
        &[vec![
            ("t1", serde_json::json!({"queries": []})),
            ("t2", serde_json::json!("not an object")),
            ("t3", serde_json::json!({"query": "kept"})),
        ]],
    )
    .await;
    assert_eq!(searched, ["kept"]);
    let invalid = Some(INVALID_SEARCH_INPUT.to_owned());
    assert_eq!(outcomes, [vec![invalid.clone(), invalid, None]]);
}

/// Controls: a batch the budget covers runs in full, and a request without
/// `max_uses` is not limited.
#[tokio::test]
async fn messages_stream_budget_admits_what_fits() {
    let (searched, outcomes) = streamed_search_outcomes(
        Some(3),
        &[vec![("t1", serde_json::json!({"queries": ["a", "b", "c"]}))]],
    )
    .await;
    assert_eq!(searched, ["a", "b", "c"]);
    assert_eq!(outcomes, [vec![None]]);

    let (searched, outcomes) = streamed_search_outcomes(
        None,
        &[vec![
            ("t1", serde_json::json!({"queries": ["a", "b", "c", "d", "e"]})),
            ("t2", serde_json::json!({"query": "f"})),
        ]],
    )
    .await;
    assert_eq!(searched, ["a", "b", "c", "d", "e", "f"]);
    assert_eq!(outcomes, [vec![None, None]]);
}

#[tokio::test]
async fn messages_stream_multiround_single_lifecycle() {
    let (vllm_url, upstream, _v) = spawn_mock_vllm_stream(streams_at(MULTIROUND)).await;
    let (search_url, _s) = spawn_mock_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;

    let request = serde_json::json!({
        "model": "qwen3", "max_tokens": 1024, "stream": true,
        "messages": [{"role": "user", "content": "Use web_search for the latest rust version, then its date."}],
        "tools": [{"name": "web_search", "description": "s",
            "input_schema": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}}]
    });
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let mut registry_tool_params = registry_tools(
        Some(&tools),
        &GatewayToolMap::default(),
        &UpstreamServerTools::default(),
        &[],
    )
    .expect("valid declarations");
    let mut gateway_executors = exec_ctx.gateway_executors.clone();
    let registry = Arc::new(
        ToolRegistry::build_with_handlers(&mut registry_tool_params, &mut gateway_executors)
            .await
            .unwrap(),
    );

    let stream = run_test_messages_stream(request, registry, Arc::clone(&exec_ctx)).await;
    let sse = stream.collect::<Vec<_>>().await.join("");

    assert!(
        upstream.calls.load(Ordering::SeqCst) >= 2,
        "at least a tool round + a final round"
    );
    assert_eq!(
        sse.matches("event: message_start").count(),
        1,
        "one message_start across rounds"
    );
    assert_eq!(
        sse.matches("event: message_stop").count(),
        1,
        "one message_stop across rounds"
    );
    assert!(
        !sse.contains(r#""type":"tool_use""#),
        "gateway tool_use suppressed in the client stream"
    );
    assert!(
        !sse.contains("response.output_text.delta"),
        "no raw Responses SSE leaks"
    );
    // Contiguous surfaced indices across rounds.
    let mut idx = Vec::new();
    for line in sse.lines() {
        if let Some(d) = line.strip_prefix("data: ")
            && let Ok(ev) = serde_json::from_str::<Value>(d)
            && ev["type"] == "content_block_start"
        {
            idx.push(ev["index"].as_u64().expect("index"));
        }
    }
    assert_eq!(
        idx,
        (0..idx.len() as u64).collect::<Vec<_>>(),
        "contiguous indices: {idx:?}"
    );
    // Part of #315: the recording's rounds report 174+199 and 12128+612 tokens.
    // The one terminal message_delta carries both; message_start keeps round one's.
    let events: Vec<Value> = sse
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str(data).ok())
        .collect();
    let start = events
        .iter()
        .find(|e| e["type"] == "message_start")
        .expect("message_start");
    assert_eq!(
        start["message"]["usage"],
        serde_json::json!({"input_tokens": 174, "output_tokens": 0})
    );
    let delta = events
        .iter()
        .find(|e| e["type"] == "message_delta")
        .expect("message_delta");
    assert_eq!(
        delta["usage"],
        serde_json::json!({"input_tokens": 12302, "output_tokens": 811}),
        "terminal usage sums every round"
    );
}

/// The per-round tool-call limit is a client-visible failure: round one is the
/// recorded multi-round cassette's gateway-tool turn, and round two crosses the
/// limit. The handler must deliver `api_error`, stop the tool loop, and never
/// emit a successful terminal; the recorded round's tools still execute and
/// their results are fed back before the boundary fails.
#[tokio::test]
async fn messages_stream_over_tool_call_limit_after_a_gateway_round_errors_without_terminal() {
    let first = streams_at(MULTIROUND).remove(0);
    let over_limit = over_limit_round_stream(TOOL_CALLS_PER_ROUND + 1);
    let (vllm_url, upstream, _v) = spawn_mock_vllm_stream(vec![first, over_limit]).await;
    let (search_url, captured, _search) = spawn_recording_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;

    let request = serde_json::json!({
        "model": "qwen3", "max_tokens": 1024, "stream": true,
        "messages": [{"role": "user", "content": "Use web_search twice, one at a time."}],
        "tools": [{"name": "web_search", "description": "s",
            "input_schema": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}}]
    });
    let registry = registry_for(&request, &exec_ctx).await;
    let stream = run_test_messages_stream(request, registry, Arc::clone(&exec_ctx)).await;
    let sse = stream.collect::<Vec<_>>().await.join("");

    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "the tool loop stops after the over-limit round"
    );
    assert!(
        sse.contains("event: error") && sse.contains(r#""type":"api_error""#) && sse.contains("tool-call limit"),
        "the handler delivers the ingestion api_error: {sse}"
    );
    assert!(
        !sse.contains("event: message_stop"),
        "the error must not be followed by a successful terminal: {sse}"
    );
    assert!(
        !sse.contains(r#""stop_reason":"end_turn""#),
        "no successful stop reason is emitted: {sse}"
    );

    // Only the recorded round's two searches ran; the over-limit round never
    // reaches dispatch.
    assert_eq!(
        captured.lock().unwrap().len(),
        2,
        "the recorded gateway round executed its two searches"
    );

    // The second inference carries the recorded round's tool results, proving
    // the loop continued past that round before the boundary failed.
    let requests = upstream.requests.lock().await;
    assert_eq!(requests.len(), 2);
    let tool_results = requests[1]["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .and_then(|message| message["content"].as_array())
        .expect("tool results fed back")
        .iter()
        .filter(|block| block["type"] == "tool_result")
        .count();
    assert_eq!(tool_results, 2, "both recorded tool results reached the next round");
}

#[tokio::test]
async fn messages_stream_preserves_multi_block_system_across_rounds() {
    let (vllm_url, upstream, _v) = spawn_mock_vllm_stream(cassette_turn_streams()).await;
    let (search_url, _s) = spawn_mock_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;

    let system = serde_json::json!([
        {"type": "text", "text": "<attribution>session-1</attribution>"},
        {"type": "text", "text": "You are helpful."}
    ]);
    let request = serde_json::json!({
        "model": "qwen3",
        "max_tokens": 1024,
        "stream": true,
        "system": system,
        "messages": [{"role": "user", "content": "What is the latest stable Rust release? Use web_search."}],
        "tools": [{"name": "web_search", "description": "s",
            "input_schema": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}}]
    });
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let mut registry_tool_params = registry_tools(
        Some(&tools),
        &GatewayToolMap::default(),
        &UpstreamServerTools::default(),
        &[],
    )
    .expect("valid declarations");
    let mut gateway_executors = exec_ctx.gateway_executors.clone();
    let registry = Arc::new(
        ToolRegistry::build_with_handlers(&mut registry_tool_params, &mut gateway_executors)
            .await
            .unwrap(),
    );

    let stream = run_test_messages_stream(request, registry, Arc::clone(&exec_ctx)).await;
    let _chunks: Vec<String> = stream.collect().await;

    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "one tool round + one final round"
    );
    let requests = upstream.requests.lock().await;
    assert_eq!(
        requests[0]["system"], system,
        "round 1 forwards the system blocks verbatim"
    );
    assert_eq!(
        requests[1]["system"], system,
        "round 2 still carries the system blocks unchanged"
    );
}

#[tokio::test]
async fn messages_stream_preserves_claude_code_cache_control_across_rounds() {
    let streams = cassette_turn_streams()
        .into_iter()
        .map(|stream| stream.replace(r#""web_search""#, r#""WebSearch""#))
        .collect();
    let (vllm_url, upstream, _v) = spawn_mock_vllm_stream(streams).await;
    let (search_url, _s) = spawn_mock_search().await;
    let mut exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
    Arc::get_mut(&mut exec_ctx).unwrap().messages.gateway_tools =
        GatewayToolMap::from_pairs([("WebSearch", "web_search")]);

    let mut request: Value = serde_json::from_str(CLAUDE_CODE_CACHE_CONTROL_REQUEST).unwrap();
    request["stream"] = Value::Bool(true);
    let original_system = request["system"].clone();
    let original_user_message = request["messages"][0].clone();
    let original_tools = request["tools"].clone();
    let tools: Vec<ToolParam> = serde_json::from_value(original_tools.clone()).unwrap();
    let mut registry_tool_params = registry_tools(
        Some(&tools),
        &exec_ctx.messages.gateway_tools,
        &exec_ctx.messages.upstream_server_tools,
        &[],
    )
    .expect("valid declarations");
    let mut gateway_executors = exec_ctx.gateway_executors.clone();
    let registry = Arc::new(
        ToolRegistry::build_with_handlers(&mut registry_tool_params, &mut gateway_executors)
            .await
            .unwrap(),
    );

    let stream = run_test_messages_stream(request, registry, Arc::clone(&exec_ctx)).await;
    let _chunks: Vec<String> = stream.collect().await;

    let requests = upstream.requests.lock().await;
    assert_eq!(requests.len(), 2, "tool round + final round");
    for upstream_request in requests.iter() {
        assert_eq!(upstream_request["system"], original_system);
        assert_eq!(upstream_request["messages"][0], original_user_message);
        assert_eq!(upstream_request["tools"], original_tools);
    }
    assert_eq!(
        requests[1]["system"][0]["cache_control"],
        serde_json::json!({"type": "ephemeral", "ttl": "1h"})
    );
    assert_eq!(
        requests[1]["system"][1]["cache_control"],
        serde_json::json!({"type": "ephemeral", "ttl": "5m"})
    );
    assert_eq!(
        requests[1]["messages"][0]["content"][0]["cache_control"],
        serde_json::json!({"type": "ephemeral", "ttl": "5m"})
    );
    assert_eq!(
        requests[1]["tools"][1]["cache_control"],
        serde_json::json!({"type": "ephemeral", "ttl": "1h"})
    );
    assert!(requests[1]["tools"][0].get("cache_control").is_none());
}

/// A terminal `stop_reason` or transport `[DONE]` cannot substitute for `message_stop`.
#[tokio::test]
async fn incomplete_rounds_never_dispatch_tools_or_report_success() {
    for tool in [false, true] {
        for terminal_delta in [false, true] {
            for done_marker in [false, true] {
                let block = if tool {
                    serde_json::json!({"type":"tool_use", "id":"search", "name":"web_search", "input":{}})
                } else {
                    serde_json::json!({"type":"text", "text":""})
                };
                let mut events = vec![
                    serde_json::json!({"type":"message_start", "message":{"id":"m"}}),
                    serde_json::json!({"type":"content_block_start", "index":0, "content_block":block}),
                ];
                if tool {
                    events.push(serde_json::json!({"type":"content_block_delta", "index":0,
                        "delta":{"type":"input_json_delta", "partial_json":"{\"query\":\"rust\"}"}}));
                }
                events.push(serde_json::json!({"type":"content_block_stop", "index":0}));
                if terminal_delta {
                    events.push(serde_json::json!({"type":"message_delta", "delta":{
                        "stop_reason":if tool { "tool_use" } else { "end_turn" }
                    }}));
                }
                let mut body = String::new();
                for event in events {
                    write!(body, "data: {event}\n\n").unwrap();
                }
                if done_marker {
                    body.push_str("data: [DONE]\n\n");
                }
                assert_failed_stream(vec![body], 0, "message_stop").await;
            }
        }
    }
    assert_failed_stream(vec![String::new()], 0, "message_stop").await;
    // A completed tool round must not make an incomplete later round successful.
    assert_failed_stream(
        vec![cassette_turn_streams().remove(0), String::new()],
        1,
        "message_stop",
    )
    .await;
}

async fn assert_failed_stream(streams: Vec<String>, expected_searches: usize, expected_error: &str) {
    let (vllm_url, upstream, vllm) = spawn_mock_vllm_stream(streams).await;
    let searches = Arc::new(AtomicUsize::new(0));
    let search_calls = Arc::clone(&searches);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let search_url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/v1/search",
        get(move || {
            search_calls.fetch_add(1, Ordering::SeqCst);
            async { Json(serde_json::json!({"results":{"web":[],"news":[]}})) }
        }),
    );
    let search = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
    let request = serde_json::json!({
        "model":"test", "max_tokens":64, "stream":true,
        "messages":[{"role":"user", "content":"Search"}],
        "tools":[{"name":"web_search", "input_schema":{"type":"object"}}]
    });
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let mut params = registry_tools(
        Some(&tools),
        &GatewayToolMap::default(),
        &UpstreamServerTools::default(),
        &[],
    )
    .expect("valid declarations");
    let mut handlers = exec_ctx.gateway_executors.clone();
    let registry = Arc::new(
        ToolRegistry::build_with_handlers(&mut params, &mut handlers)
            .await
            .unwrap(),
    );
    let stream = run_test_messages_stream(request, registry, exec_ctx).await;
    let sse = tokio::time::timeout(std::time::Duration::from_secs(5), stream.collect::<Vec<_>>())
        .await
        .expect("finite incomplete stream")
        .join("");
    vllm.abort();
    search.abort();
    let _ = tokio::join!(vllm, search);

    assert_eq!(
        searches.load(Ordering::SeqCst),
        expected_searches,
        "no tool execution from incomplete round"
    );
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        expected_searches + 1,
        "no continuation after EOF"
    );
    assert!(!sse.contains("DO_NOT_ECHO"), "error must not expose upstream content");
    assert_eq!(sse.matches("event: error").count(), 1, "one error: {sse}");
    assert!(sse.contains(expected_error), "expected error missing: {sse}");
    assert!(!sse.contains("event: message_stop"), "no successful completion: {sse}");
    assert!(
        !sse.contains("event: message_delta"),
        "no successful terminal metadata: {sse}"
    );
}

#[tokio::test]
async fn messages_stream_rejects_malformed_json_before_tools_or_completion() {
    let invalid = "data: {\"private\":\"DO_NOT_ECHO\",\n\n";
    let streams = cassette_turn_streams();
    for (index, body) in streams.iter().enumerate() {
        let damaged = body.replacen("event: message_stop", &format!("{invalid}event: message_stop"), 1);
        assert_ne!(&damaged, body, "fixture contains a terminal");
        let mut rounds = streams[..index].to_vec();
        rounds.push(damaged);
        assert_failed_stream(rounds, index, "invalid JSON in upstream Messages stream").await;
    }
}

#[tokio::test]
async fn messages_stream_ignores_well_formed_unknown_events() {
    let streams = cassette_turn_streams()
        .into_iter()
        .map(|body| format!("data: {{\"type\":\"future_event\",\"extension\":1}}\n\n: heartbeat\n\n{body}"))
        .collect();
    assert_messages_stream_presents_one_message(streams).await;
}

#[tokio::test]
async fn messages_stream_rejects_terminal_with_open_content_blocks() {
    let streams = cassette_turn_streams();
    for (round, body) in streams.iter().enumerate() {
        let frames: Vec<&str> = body.split_inclusive("\n\n").collect();
        let stops: Vec<usize> = frames
            .iter()
            .enumerate()
            .filter_map(|(index, frame)| {
                frame
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .filter_map(|data| serde_json::from_str::<Value>(data).ok())
                    .any(|event| event["type"] == "content_block_stop")
                    .then_some(index)
            })
            .collect();
        assert!(!stops.is_empty(), "fixture has completed blocks");
        for stop in stops {
            let damaged: String = frames
                .iter()
                .enumerate()
                // Omit message_delta so this specifically exercises the message_stop gate.
                .filter_map(|(index, frame)| {
                    (index != stop && !frame.contains("event: message_delta")).then_some(*frame)
                })
                .collect();
            let mut rounds = streams[..round].to_vec();
            rounds.push(damaged);
            assert_failed_stream(rounds, round, "open content blocks").await;
        }
    }
}

#[tokio::test]
async fn messages_stream_rejects_invalid_block_transitions_before_dispatch() {
    use serde_json::json;
    let start = json!({"type":"content_block_start", "index":0, "content_block":{
        "type":"tool_use", "id":"search", "name":"web_search", "input":{}}});
    let delta = json!({"type":"content_block_delta", "index":0, "delta":{
        "type":"input_json_delta", "partial_json":"{\"query\":\"rust\"}"}});
    let stop = json!({"type":"content_block_stop", "index":0});
    let mut cases = vec![
        vec![start.clone(), start.clone(), delta.clone(), stop.clone()],
        vec![delta.clone(), start.clone(), stop.clone()],
        vec![stop.clone(), start.clone(), delta.clone(), stop.clone()],
        vec![start.clone(), delta.clone(), stop.clone(), delta.clone()],
        vec![start.clone(), delta.clone(), stop.clone(), stop.clone()],
        vec![start.clone(), delta.clone(), stop.clone(), start.clone(), stop.clone()],
    ];
    for event in [&start, &delta, &stop] {
        for invalid_index in [Value::Null, json!(-1), json!("0")] {
            let mut bad = event.clone();
            bad["index"] = invalid_index;
            cases.push(vec![bad]);
        }
        let mut missing = event.clone();
        missing.as_object_mut().unwrap().remove("index");
        cases.push(vec![missing]);
    }
    for events in cases {
        let mut body = format!("data: {}\n\n", json!({"type":"message_start", "message":{"id":"m"}}));
        for event in events {
            write!(body, "data: {event}\n\n").unwrap();
        }
        for event in [
            json!({"type":"message_delta", "delta":{"stop_reason":"tool_use"}}),
            json!({"type":"message_stop"}),
        ] {
            write!(body, "data: {event}\n\n").unwrap();
        }
        assert_failed_stream(vec![body], 0, "invalid content block").await;
    }
}

#[tokio::test]
async fn messages_stream_rejects_invalid_identifiers_before_dispatch() {
    use serde_json::json;
    for field in ["message_id", "tool_id", "tool_name"] {
        for invalid in [None, Some(Value::Null), Some(json!(42)), Some(json!(""))] {
            let mut start = json!({"type":"message_start", "message":{"id":"m"}});
            let mut tool = json!({"type":"content_block_start", "index":0, "content_block":{
                "type":"tool_use", "id":"search", "name":"web_search", "input":{}}});
            let (object, key) = match field {
                "message_id" => (&mut start["message"], "id"),
                "tool_id" => (&mut tool["content_block"], "id"),
                _ => (&mut tool["content_block"], "name"),
            };
            if let Some(value) = invalid {
                object[key] = value;
            } else {
                object.as_object_mut().unwrap().remove(key);
            }
            let mut body = String::new();
            for event in [
                start,
                tool,
                json!({"type":"content_block_delta", "index":0, "delta":{
                    "type":"input_json_delta", "partial_json":"{\"query\":\"rust\"}"}}),
                json!({"type":"content_block_stop", "index":0}),
                json!({"type":"message_delta", "delta":{"stop_reason":"tool_use"}}),
                json!({"type":"message_stop"}),
            ] {
                write!(body, "data: {event}\n\n").unwrap();
            }
            assert_failed_stream(vec![body], 0, "invalid identifier").await;
        }
    }
}

#[tokio::test]
async fn messages_stream_rejects_duplicate_message_starts_in_each_round() {
    let streams = cassette_turn_streams();
    for (round, body) in streams.iter().enumerate() {
        let start = body
            .split_inclusive("\n\n")
            .find(|frame| frame.contains("event: message_start"))
            .expect("fixture has a message start");
        for before_terminal in [false, true] {
            let damaged = if before_terminal {
                body.replacen("event: message_stop", &format!("{start}event: message_stop"), 1)
            } else {
                body.replacen(start, &format!("{start}{start}"), 1)
            };
            let mut rounds = streams[..round].to_vec();
            rounds.push(damaged);
            assert_failed_stream(rounds, round, "duplicate message_start").await;
        }
    }
}

#[tokio::test]
async fn messages_stream_requires_message_start_in_each_round() {
    let streams = cassette_turn_streams();
    for (round, body) in streams.iter().enumerate() {
        let start = body
            .split_inclusive("\n\n")
            .find(|frame| frame.contains("event: message_start"))
            .expect("fixture has a message start");
        let mut rounds = streams[..round].to_vec();
        rounds.push(body.replacen(start, "", 1));
        assert_failed_stream(rounds, round, "before message_start").await;
    }
    for kind in [
        "content_block_delta",
        "content_block_stop",
        "message_delta",
        "message_stop",
    ] {
        let body = format!("data: {}\n\n", serde_json::json!({"type":kind, "index":0}));
        assert_failed_stream(vec![body], 0, "before message_start").await;
    }
}

#[tokio::test]
async fn messages_stream_rejects_malformed_block_payloads() {
    use serde_json::json;
    let streams = cassette_turn_streams();
    for (round, body) in streams.iter().enumerate() {
        for (kind, field) in [
            ("content_block_start", "content_block"),
            ("content_block_delta", "delta"),
        ] {
            let line = body
                .lines()
                .find(|line| line.starts_with("data: ") && line.contains(&format!("\"type\":\"{kind}\"")))
                .expect("fixture has block events");
            for invalid in [
                Some(json!(42)),
                None,
                Some(Value::Null),
                Some(json!([])),
                Some(json!({})),
                Some(json!({"type": null})),
                Some(json!({"type": 42})),
                Some(json!({"type": ""})),
            ] {
                let mut event: Value = serde_json::from_str(line.strip_prefix("data: ").unwrap()).unwrap();
                if let Some(payload) = invalid {
                    event[field] = payload;
                } else {
                    event.as_object_mut().unwrap().remove(field);
                }
                let mut rounds = streams[..round].to_vec();
                rounds.push(body.replacen(line, &format!("data: {event}"), 1));
                assert_failed_stream(rounds, round, "invalid content block payload").await;
            }
        }
    }
}

#[tokio::test]
async fn messages_stream_allows_named_extension_blocks_and_deltas() {
    use serde_json::json;
    let mut extension = String::new();
    for event in [
        json!({"type":"content_block_start", "index":999,
            "content_block":{"type":"future_block", "extension":"opaque"}}),
        json!({"type":"content_block_delta", "index":999,
            "delta":{"type":"future_delta", "extension":"opaque"}}),
        json!({"type":"content_block_delta", "index":999,
            "delta":{"type":"text_delta", "text":"extension text"}}),
        json!({"type":"content_block_stop", "index":999}),
    ] {
        write!(extension, "data: {event}\n\n").unwrap();
    }
    let streams = cassette_turn_streams()
        .into_iter()
        .map(|body| {
            body.replacen(
                "event: content_block_start",
                &format!("{extension}event: content_block_start"),
                1,
            )
        })
        .collect();
    let sse = assert_messages_stream_presents_one_message(streams).await;
    let events: Vec<Value> = sse
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    let extension_indices: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "content_block_start" && event["content_block"]["type"] == "future_block")
        .map(|event| event["index"].as_u64().unwrap())
        .collect();
    assert_eq!(extension_indices.len(), 2, "one extension block from each round");
    assert_ne!(extension_indices[0], extension_indices[1]);
    for index in extension_indices {
        assert_ne!(index, 999, "upstream index must be rebased");
        let actual: Vec<_> = events
            .iter()
            .filter(|event| event["index"].as_u64() == Some(index))
            .cloned()
            .collect();
        assert_eq!(
            actual,
            vec![
                json!({"type":"content_block_start", "index":index,
                "content_block":{"type":"future_block", "extension":"opaque"}}),
                json!({"type":"content_block_delta", "index":index,
                "delta":{"type":"future_delta", "extension":"opaque"}}),
                json!({"type":"content_block_delta", "index":index,
                "delta":{"type":"text_delta", "text":"extension text"}}),
                json!({"type":"content_block_stop", "index":index}),
            ]
        );
    }
}

#[tokio::test]
async fn messages_stream_rejects_non_string_delta_content() {
    use serde_json::json;
    let streams = cassette_turn_streams();
    for (round, body) in streams.iter().enumerate() {
        let line = body
            .lines()
            .find(|line| line.starts_with("data: ") && line.contains("\"type\":\"content_block_delta\""))
            .expect("fixture has a delta");
        for (kind, field) in [
            ("text_delta", "text"),
            ("thinking_delta", "thinking"),
            ("signature_delta", "signature"),
            ("input_json_delta", "partial_json"),
        ] {
            for invalid in [None, Some(Value::Null), Some(json!(42)), Some(json!([]))] {
                let mut event: Value = serde_json::from_str(line.strip_prefix("data: ").unwrap()).unwrap();
                event["delta"] = json!({"type":kind});
                if let Some(value) = invalid {
                    event["delta"][field] = value;
                }
                let mut rounds = streams[..round].to_vec();
                rounds.push(body.replacen(line, &format!("data: {event}"), 1));
                assert_failed_stream(rounds, round, "invalid content block delta").await;
            }
        }
    }
}

#[tokio::test]
async fn messages_stream_allows_empty_string_fragments() {
    let streams = cassette_turn_streams()
        .into_iter()
        .map(|body| {
            let mut with_empty = String::new();
            for frame in body.split_inclusive("\n\n") {
                for line in frame.lines().filter_map(|line| line.strip_prefix("data: ")) {
                    let Ok(mut event) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    if event["type"] != "content_block_delta" {
                        continue;
                    }
                    let field = match event["delta"]["type"].as_str() {
                        Some("text_delta") => "text",
                        Some("thinking_delta") => "thinking",
                        Some("signature_delta") => "signature",
                        Some("input_json_delta") => "partial_json",
                        _ => continue,
                    };
                    event["delta"][field] = Value::from("");
                    write!(with_empty, "data: {event}\n\n").unwrap();
                }
                with_empty.push_str(frame);
            }
            with_empty
        })
        .collect();
    assert_messages_stream_presents_one_message(streams).await;
}

#[tokio::test]
async fn messages_stream_rejects_incompatible_known_deltas() {
    use serde_json::json;
    let streams = cassette_turn_streams();
    for (round, body) in streams.iter().enumerate() {
        let start = body
            .lines()
            .find(|line| line.starts_with("data: ") && line.contains("\"type\":\"content_block_start\""))
            .expect("fixture has a block start");
        let delta = body
            .lines()
            .find(|line| line.starts_with("data: ") && line.contains("\"type\":\"content_block_delta\""))
            .expect("fixture has a delta");
        for block_kind in ["text", "thinking", "tool_use"] {
            for (delta_kind, field, expected_block) in [
                ("text_delta", "text", "text"),
                ("thinking_delta", "thinking", "thinking"),
                ("signature_delta", "signature", "thinking"),
                ("input_json_delta", "partial_json", "tool_use"),
            ] {
                if block_kind == expected_block {
                    continue;
                }
                let mut bad_start: Value = serde_json::from_str(start.strip_prefix("data: ").unwrap()).unwrap();
                bad_start["content_block"] = json!({"type":block_kind, "text":"", "thinking":"",
                    "id":"client_call", "name":"client_function", "input":{}});
                let mut bad_delta: Value = serde_json::from_str(delta.strip_prefix("data: ").unwrap()).unwrap();
                bad_delta["delta"] = json!({"type":delta_kind, field:""});
                let damaged = body.replacen(start, &format!("data: {bad_start}"), 1).replacen(
                    delta,
                    &format!("data: {bad_delta}"),
                    1,
                );
                let mut rounds = streams[..round].to_vec();
                rounds.push(damaged);
                assert_failed_stream(rounds, round, "incompatible content block delta").await;
            }
        }
    }
}

#[tokio::test]
async fn messages_stream_rejects_duplicate_tool_ids() {
    use serde_json::json;
    for second_name in ["web_search", "client_function"] {
        let mut body = String::new();
        for event in [
            json!({"type":"message_start", "message":{"id":"m"}}),
            json!({"type":"content_block_start", "index":0, "content_block":{
                "type":"tool_use", "id":"call", "name":"web_search", "input":{}}}),
            json!({"type":"content_block_delta", "index":0, "delta":{
                "type":"input_json_delta", "partial_json":"{\"query\":\"rust\"}"}}),
            json!({"type":"content_block_stop", "index":0}),
            json!({"type":"content_block_start", "index":1, "content_block":{
                "type":"tool_use", "id":"call", "name":second_name, "input":{}}}),
            json!({"type":"content_block_delta", "index":1, "delta":{
                "type":"input_json_delta", "partial_json":"{\"query\":\"rust\"}"}}),
            json!({"type":"content_block_stop", "index":1}),
            json!({"type":"message_delta", "delta":{"stop_reason":"tool_use"}}),
            json!({"type":"message_stop"}),
        ] {
            write!(body, "data: {event}\n\n").unwrap();
        }
        assert_failed_stream(vec![body.clone()], 0, "duplicate tool identifier").await;
        let mut rounds = vec![cassette_turn_streams().remove(0)];
        rounds.push(body);
        assert_failed_stream(rounds, 1, "duplicate tool identifier").await;
    }
}

#[tokio::test]
async fn messages_stream_rejects_content_interleaved_with_message_deltas() {
    let streams = cassette_turn_streams();
    for (round, body) in streams.iter().enumerate() {
        let terminal = body
            .split_inclusive("\n\n")
            .find(|frame| frame.contains("event: message_delta"))
            .expect("fixture has a terminal delta");
        for before in ["event: content_block_start", "event: content_block_stop"] {
            let damaged = body.replacen(before, &format!("{terminal}{before}"), 1);
            assert_ne!(&damaged, body);
            let mut rounds = streams[..round].to_vec();
            rounds.push(damaged);
            assert_failed_stream(rounds, round, "invalid message_delta ordering").await;
        }
    }
}

#[tokio::test]
async fn messages_stream_allows_repeated_terminal_usage_snapshots() {
    let streams = cassette_turn_streams()
        .into_iter()
        .map(|body| {
            let terminal = body
                .split_inclusive("\n\n")
                .find(|frame| frame.contains("event: message_delta"))
                .expect("fixture has a terminal delta");
            body.replacen(terminal, &format!("{terminal}{terminal}"), 1)
        })
        .collect();
    assert_messages_stream_presents_one_message(streams).await;
}
