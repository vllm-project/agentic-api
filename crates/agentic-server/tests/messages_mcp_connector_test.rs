//! Synthetic handler-to-HTTPS acceptance tests, not captured Anthropic recordings.
//! Requires Python 3 and OpenSSL on Unix test hosts.
#![cfg(unix)]
#[allow(dead_code)]
mod common;
#[path = "messages_mcp_connector/fixture.rs"]
mod fixture;
#[path = "common/messages_database.rs"]
mod messages_database;

use std::sync::{Arc, Mutex};

use agentic_core::executor::messages_threads::MessagesThreadStore;
use agentic_core::storage::create_pool_with_schema;
use agentic_core::tool::mcp::client::test_support::with_root_certificate;
use agentic_core::types::messages::thread::MESSAGE_THREADS_BETA;
use agentic_server::app::{ServerConfig, build_router_with_auth};
use axum::Router;
use axum::body::Body;
use futures::StreamExt as _;
use http::StatusCode;
use serde_json::{Value, json};
use tower::ServiceExt;
use tracing::instrument::WithSubscriber;

const MCP_BETA: &str = "mcp-client-2025-11-20";
const REVIEW_ENDPOINTS: [(&str, bool); 3] = [
    ("/v1/messages", false),
    ("/v1/messages", true),
    ("/v1/messages/count_tokens", false),
];

fn request(url: &str, stream: bool, mode: &str) -> Value {
    let deferred = mode == "deferred";
    json!({"model":mode,"max_tokens":128,"stream":stream,"extension":{"preserved":true},
        "messages":[{"role":"user","content":"use echo"}],
        "mcp_servers":[{"type":"url","name":"counter","url":url,"authorization_token":"connector-secret"}],
        "tools":[{"type":"tool_search_tool_regex_20251119","name":"tool_search_tool_regex"},
            {"type":"mcp_toolset","mcp_server_name":"counter","default_config":{"enabled":false,"defer_loading":true},
            "configs":{"echo":{"enabled":true,"defer_loading":deferred},"fail":{"enabled":true,"defer_loading":false}}}]})
}

async fn post(router: &Router, path: &str, body: &Value) -> (StatusCode, String) {
    post_with_beta(router, path, body, MCP_BETA).await
}

async fn post_with_beta(router: &Router, path: &str, body: &Value, beta: &str) -> (StatusCode, String) {
    let mut request = http::Request::post(path)
        .header(http::header::CONTENT_TYPE, "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-beta", beta);
    if body.get("thread").is_some() {
        request = request.header("anthropic-beta", MESSAGE_THREADS_BETA);
    }
    let response = router
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[derive(Clone)]
struct LogWriter(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn trusted_post(router: &Router, path: &str, body: &Value, cert: &[u8]) -> (StatusCode, String) {
    trusted_post_with_beta(router, path, body, cert, MCP_BETA).await
}

async fn trusted_post_with_beta(
    router: &Router,
    path: &str,
    body: &Value,
    cert: &[u8],
    beta: &str,
) -> (StatusCode, String) {
    let logs = Arc::new(Mutex::new(Vec::new()));
    let writer = Arc::clone(&logs);
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .without_time()
        .with_ansi(false)
        .with_writer(move || LogWriter(Arc::clone(&writer)))
        .finish();
    let response = with_root_certificate(
        cert.to_vec(),
        post_with_beta(router, path, body, beta).with_subscriber(subscriber),
    )
    .await
    .unwrap();
    let log = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
    assert!(!log.contains("connector-secret"));
    assert!(!log.contains("wrong-secret"));
    assert!(!response.1.contains("connector-secret"));
    assert!(!response.1.contains("wrong-secret"));
    response
}

struct ReviewExchange {
    status: StatusCode,
    public: Value,
    upstream: Vec<Value>,
    mcp_methods: Vec<String>,
}

struct ReviewFixture {
    mcp: fixture::HttpsMcp,
    upstream: fixture::Requests,
    task: tokio::task::JoinHandle<()>,
    router: Router,
}

impl ReviewFixture {
    async fn start() -> Self {
        let mcp = fixture::HttpsMcp::start().await;
        let (url, upstream, task) = fixture::inference().await;
        let router = build_router_with_auth(
            common::test_state(&common::test_config(&url)).await,
            &ServerConfig::from_env(),
            None,
        );
        Self {
            mcp,
            upstream,
            task,
            router,
        }
    }

    async fn exchange(&self, path: &str, beta: &str, body: &Value) -> ReviewExchange {
        let upstream_before = self.upstream.lock().await.len();
        let mcp_before = self.mcp.observations().await.len();
        let (status, response) = trusted_post_with_beta(&self.router, path, body, &self.mcp.certificate, beta).await;
        let public = if response.starts_with("event: ") {
            let events = response
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .collect();
            Value::Array(events)
        } else {
            serde_json::from_str(&response).unwrap_or(Value::String(response))
        };
        let upstream = self.upstream.lock().await[upstream_before..].to_vec();
        let mcp_methods = self.mcp.observations().await[mcp_before..]
            .iter()
            .map(|entry| entry["method"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        ReviewExchange {
            status,
            public,
            upstream,
            mcp_methods,
        }
    }

    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
        self.mcp.stop().await;
    }
}

fn blocks(response: &str, stream: bool) -> Vec<Value> {
    if !stream {
        let response: Value = serde_json::from_str(response).unwrap();
        assert_eq!(response["usage"]["output_tokens"], 6);
        return response["content"].as_array().unwrap().clone();
    }
    let events = response
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        events.iter().filter(|event| event["type"] == "message_start").count(),
        1
    );
    assert_eq!(events.iter().filter(|event| event["type"] == "message_stop").count(), 1);
    let starts = events
        .iter()
        .filter(|event| event["type"] == "content_block_start")
        .collect::<Vec<_>>();
    let stops = events
        .iter()
        .filter(|event| event["type"] == "content_block_stop")
        .collect::<Vec<_>>();
    assert_eq!(starts.len(), stops.len());
    for (index, (start, stop)) in starts.iter().zip(stops).enumerate() {
        assert_eq!(start["index"], index);
        assert_eq!(stop["index"], index);
    }
    let terminal = events.iter().find(|event| event["type"] == "message_delta").unwrap();
    assert_eq!(terminal["usage"]["output_tokens"], 6);
    starts
        .into_iter()
        .map(|start| {
            let mut block = start["content_block"].clone();
            if block["type"] == "mcp_tool_use" {
                assert_eq!(block["input"], json!({}), "arguments are sent only in deltas");
            }
            if block["type"] == "mcp_tool_result" {
                assert!(
                    !events
                        .iter()
                        .any(|event| event["type"] == "content_block_delta" && event["index"] == start["index"]),
                    "the result is complete in its start event"
                );
            }
            let input = events
                .iter()
                .filter(|event| event["type"] == "content_block_delta" && event["index"] == start["index"])
                .filter_map(|event| event["delta"]["partial_json"].as_str())
                .collect::<String>();
            if !input.is_empty() {
                block["input"] = serde_json::from_str(&input).unwrap();
            }
            block
        })
        .collect()
}

fn assert_normalized(body: &Value) {
    assert!(body.get("mcp_servers").is_none());
    assert!(!body.to_string().contains("connector-secret"));
    assert_eq!(body["extension"]["preserved"], true);
    let tools = body["tools"].as_array().unwrap();
    assert!(tools.iter().all(|tool| tool["type"] != "mcp_toolset"));
    assert!(tools.iter().any(|tool| tool["name"] == "mcp__counter__echo"));
    assert!(tools.iter().any(|tool| tool["name"] == "mcp__counter__fail"));
    assert!(!tools.iter().any(|tool| tool["name"] == "mcp__counter__disabled"));
}

#[tokio::test]
async fn pr_review_pinned_catalog_fails_before_discovery_or_upstream() {
    let fixture = ReviewFixture::start().await;
    let mut exchanges = Vec::new();
    for (path, stream) in REVIEW_ENDPOINTS {
        let mut body = request(&fixture.mcp.url, stream, "echo");
        body["tools"][1]["tools"] = json!([{
            "name":"echo",
            "description":"Return the input text",
            "input_schema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}
        }]);
        if path.ends_with("count_tokens") {
            body.as_object_mut().unwrap().remove("max_tokens");
        }
        let exchange = fixture.exchange(path, "mcp-client-2026-09-15", &body).await;
        exchanges.push((path, stream, exchange));
    }
    fixture.stop().await;

    for (path, stream, exchange) in exchanges {
        assert_eq!(exchange.status, StatusCode::BAD_REQUEST, "{path} stream={stream}");
        assert_eq!(exchange.public["type"], "error");
        assert!(
            exchange.public["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("mcp_toolset.tools"))
        );
        assert!(exchange.upstream.is_empty(), "{path} stream={stream}");
        assert!(exchange.mcp_methods.is_empty(), "{path} stream={stream}");
    }
}

#[tokio::test]
async fn pr_review_pure_malformed_mcp_round_never_projects_or_reinfers() {
    let fixture = ReviewFixture::start().await;
    let mut exchanges = Vec::new();
    for stream in [false, true] {
        // The fixture emits null in JSON and serializes the same null value as an SSE argument delta.
        let body = request(&fixture.mcp.url, stream, "pure_bad_input");
        let exchange = fixture.exchange("/v1/messages", MCP_BETA, &body).await;
        exchanges.push((stream, exchange));
    }
    fixture.stop().await;

    for (stream, exchange) in exchanges {
        if stream {
            assert_eq!(exchange.status, StatusCode::OK);
            let events = exchange.public.as_array().unwrap();
            assert_eq!(events.last().unwrap()["type"], "error");
            assert_eq!(events.last().unwrap()["error"]["type"], "api_error");
            assert!(events.iter().all(|event| !matches!(
                event["type"].as_str(),
                Some("content_block_start" | "content_block_delta" | "message_stop")
            )));
        } else {
            assert!(exchange.status.is_server_error());
            assert_eq!(exchange.public["type"], "error");
            assert_eq!(exchange.public["error"]["type"], "api_error");
            assert!(exchange.public.get("content").is_none());
        }
        assert_eq!(exchange.upstream.len(), 1, "stream={stream}");
        assert!(
            !exchange.mcp_methods.iter().any(|method| method == "tools/call"),
            "stream={stream}"
        );
    }
}

#[tokio::test]
async fn pr_review_empty_server_list_replays_completed_calls_without_discovery() {
    let fixture = ReviewFixture::start().await;
    let mut exchanges = Vec::new();
    for (path, stream) in REVIEW_ENDPOINTS {
        for (case, servers) in [
            ("replay_omitted_servers", None),
            ("replay_null_servers", Some(Value::Null)),
            ("replay_empty_servers", Some(json!([]))),
        ] {
            let mut body = json!({
                "model":"review_replay", "max_tokens":128,"stream":stream, "tools":[],
                "messages":[
                    {"role":"user","content":"use echo"},
                    {"role":"assistant","content":[
                        {"type":"mcp_tool_use","id":"prior","server_name":"counter","name":"echo","input":{"text":"hello"}},
                        {"type":"mcp_tool_result","tool_use_id":"prior","content":"fixture output: hello","is_error":false},
                        {"type":"text","text":"done"}
                    ]},
                    {"role":"user","content":"continue"}
                ]
            });
            if let Some(servers) = servers {
                body["mcp_servers"] = servers;
            }
            if path.ends_with("count_tokens") {
                body.as_object_mut().unwrap().remove("max_tokens");
            }
            let exchange = fixture.exchange(path, MCP_BETA, &body).await;
            exchanges.push((path, stream, case, exchange));
        }
    }
    fixture.stop().await;

    for (path, stream, case, exchange) in exchanges {
        assert_eq!(exchange.status, StatusCode::OK, "{path} stream={stream}: {case}");
        assert_eq!(exchange.upstream.len(), 1, "{path} stream={stream}: {case}");
        assert!(exchange.mcp_methods.is_empty(), "{path} stream={stream}: {case}");
        let messages = &exchange.upstream[0]["messages"];
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(
            messages[1]["content"][0],
            json!({"type":"tool_use","id":"prior","name":"mcp__counter__echo","input":{"text":"hello"}}),
            "{path} stream={stream}: {case}"
        );
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(
            messages[2]["content"][0],
            json!({"type":"tool_result","tool_use_id":"prior","content":"fixture output: hello","is_error":false}),
            "{path} stream={stream}: {case}"
        );
        assert_eq!(messages[3]["content"][0], json!({"type":"text","text":"done"}));
    }
}

#[tokio::test]
async fn https_bearer_json_sse_search_replay_and_count_tokens() {
    let mcp = fixture::HttpsMcp::start().await;
    let (url, requests, task) = fixture::inference().await;
    let router = build_router_with_auth(
        common::test_state(&common::test_config(&url)).await,
        &ServerConfig::from_env(),
        None,
    );
    for stream in [false, true] {
        for mode in ["echo", "fail", "deferred"] {
            let body = request(&mcp.url, stream, mode);
            let before = requests.lock().await.len();
            let (status, response) = trusted_post(&router, "/v1/messages", &body, &mcp.certificate).await;
            assert_eq!(status, StatusCode::OK, "{response}");
            let content = blocks(&response, stream);
            let call = content.iter().find(|block| block["type"] == "mcp_tool_use").unwrap();
            assert_eq!(call["id"], "call");
            assert_eq!(call["server_name"], "counter");
            assert_eq!(call["input"]["text"], "hello");
            assert_eq!(call["name"], if mode == "fail" { "fail" } else { "echo" });
            let result = content.iter().find(|block| block["type"] == "mcp_tool_result").unwrap();
            assert_eq!(result["tool_use_id"], "call");
            assert_eq!(result["is_error"], mode == "fail");
            let output = result["content"][0]["text"].as_str().unwrap();
            if mode == "fail" {
                assert!(output.contains("fixture error"));
            } else {
                assert_eq!(output, "fixture output: hello");
            }
            let captured = requests.lock().await;
            assert_eq!(captured.len(), before + 2);
            assert_normalized(&captured[before]);
            assert_eq!(captured[before + 1]["messages"][2]["content"][0]["type"], "tool_result");
            if mode == "deferred" {
                assert_eq!(
                    captured[before + 1]["messages"][1]["content"][0]["input"]["pattern"],
                    "echo"
                );
                assert_eq!(
                    captured[before + 1]["messages"][1]["content"][1]["content"]["tool_references"][0]["tool_name"],
                    "mcp__counter__echo"
                );
            }
            drop(captured);
            verify_replay(&router, &mcp, &requests, &body, content, mode).await;
            verify_count(&router, &mcp, &requests, before, body).await;
        }
    }
    let observations = mcp.observations().await;
    assert!(observations.iter().all(|entry| entry["authorized"] == true));
    let calls = observations
        .iter()
        .filter(|entry| entry["method"] == "tools/call")
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 6);
    assert!(
        calls
            .iter()
            .all(|entry| entry["params"]["arguments"]["text"] == "hello")
    );
    task.abort();
    let _ = task.await;
    mcp.stop().await;
}

async fn verify_replay(
    router: &Router,
    mcp: &fixture::HttpsMcp,
    requests: &fixture::Requests,
    body: &Value,
    content: Vec<Value>,
    mode: &str,
) {
    let tool = if mode == "fail" { "fail" } else { "echo" };
    let internal_name = format!("mcp__counter__{tool}");
    let mut replay = body.clone();
    replay["tools"][1]["configs"].as_object_mut().unwrap().remove(tool);
    replay["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role":"assistant","content":content}));
    let before = requests.lock().await.len();
    let (status, response) = trusted_post(router, "/v1/messages", &replay, &mcp.certificate).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let captured = requests.lock().await;
    assert_eq!(captured.len(), before + 1);
    let last = captured.last().unwrap();
    let history = last["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .collect::<Vec<_>>();
    let call = history.iter().find(|block| block["type"] == "tool_use").unwrap();
    assert_eq!(call["name"], internal_name);
    assert_eq!(call["input"]["text"], "hello");
    assert!(
        history
            .iter()
            .any(|block| block["type"] == "tool_result" && block["tool_use_id"] == "call")
    );
    assert!(
        !last["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == internal_name)
    );
    if mode == "deferred" {
        let search = history.iter().find(|block| block["type"] == "server_tool_use").unwrap();
        assert_eq!(search["input"]["pattern"], "echo");
        let result = history
            .iter()
            .find(|block| block["type"] == "tool_search_tool_result")
            .unwrap();
        assert_eq!(result["content"]["tool_references"], json!([]));
    }
}

async fn verify_count(
    router: &Router,
    mcp: &fixture::HttpsMcp,
    requests: &fixture::Requests,
    generation_index: usize,
    mut body: Value,
) {
    let calls_before = mcp
        .observations()
        .await
        .into_iter()
        .filter(|entry| entry["method"] == "tools/call")
        .count();
    body.as_object_mut().unwrap().remove("max_tokens");
    let (status, response) = trusted_post(router, "/v1/messages/count_tokens", &body, &mcp.certificate).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(serde_json::from_str::<Value>(&response).unwrap()["input_tokens"], 42);
    {
        let captured = requests.lock().await;
        let counted = captured.last().unwrap();
        assert_normalized(counted);
        assert_eq!(counted["tools"], captured[generation_index]["tools"]);
        assert_eq!(counted["messages"], captured[generation_index]["messages"]);
        assert!(counted.get("max_tokens").is_none());
    }
    assert_eq!(
        mcp.observations()
            .await
            .into_iter()
            .filter(|entry| entry["method"] == "tools/call")
            .count(),
        calls_before
    );
}

#[tokio::test]
async fn tls_auth_and_deferred_configuration_fail_before_inference() {
    let mcp = fixture::HttpsMcp::start().await;
    let (url, requests, task) = fixture::inference().await;
    let router = build_router_with_auth(
        common::test_state(&common::test_config(&url)).await,
        &ServerConfig::from_env(),
        None,
    );
    let body = request(&mcp.url, false, "deferred");
    let (status, response) = post(&router, "/v1/messages", &body).await;
    assert!(!status.is_success(), "an untrusted fixture certificate must fail");
    assert!(!response.contains("connector-secret"));
    let mut wrong = body.clone();
    wrong["mcp_servers"][0]["authorization_token"] = json!("wrong-secret");
    let (status, _) = trusted_post(&router, "/v1/messages", &wrong, &mcp.certificate).await;
    assert!(!status.is_success());
    assert!(
        mcp.observations()
            .await
            .iter()
            .any(|entry| entry["authorized"] == false)
    );
    for path in ["/v1/messages", "/v1/messages/count_tokens"] {
        let mut missing = body.clone();
        missing["tools"].as_array_mut().unwrap().remove(0);
        let (status, response) = trusted_post(&router, path, &missing, &mcp.certificate).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
        assert!(response.contains("upstream-hosted tool search"));
        let mut deferred_search = body.clone();
        deferred_search["tools"][0]["defer_loading"] = json!(true);
        let (status, response) = trusted_post(&router, path, &deferred_search, &mcp.certificate).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
        assert!(response.contains("cannot be deferred"));
        let mut unknown_search = body.clone();
        unknown_search["tools"][0]["type"] = json!("tool_search_tool_regex_20251120");
        let (status, response) = trusted_post(&router, path, &unknown_search, &mcp.certificate).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
        assert!(response.contains("upstream-hosted tool search"));
    }
    assert!(requests.lock().await.is_empty());
    task.abort();
    let _ = task.await;
    mcp.stop().await;
}

#[tokio::test]
async fn both_documented_search_versions_admit_deferred_tools() {
    let mcp = fixture::HttpsMcp::start().await;
    let (url, _, task) = fixture::inference().await;
    let router = build_router_with_auth(
        common::test_state(&common::test_config(&url)).await,
        &ServerConfig::from_env(),
        None,
    );
    for (kind, name) in [
        ("tool_search_tool_regex_20251119", "tool_search_tool_regex"),
        ("tool_search_tool_bm25_20251119", "tool_search_tool_bm25"),
    ] {
        for stream in [false, true] {
            let mut body = request(&mcp.url, stream, "deferred");
            body["model"] = json!("echo");
            body["tools"][0] = json!({"type":kind,"name":name});
            body["tools"][1]["configs"]["not_currently_listed"] = json!({"enabled":true});
            let (status, response) = trusted_post(&router, "/v1/messages", &body, &mcp.certificate).await;
            assert_eq!(status, StatusCode::OK, "{kind}: {response}");
            assert!(
                blocks(&response, stream)
                    .iter()
                    .any(|block| block["type"] == "mcp_tool_result")
            );
        }
    }
    assert_eq!(call_count(&mcp).await, 4);
    task.abort();
    let _ = task.await;
    mcp.stop().await;
}

#[tokio::test]
async fn dropping_a_live_mcp_call_stream_before_completion_never_dispatches() {
    let mcp = fixture::HttpsMcp::start().await;
    let (url, requests, task) = fixture::inference().await;
    let router = build_router_with_auth(
        common::test_state(&common::test_config(&url)).await,
        &ServerConfig::from_env(),
        None,
    );
    let body = request(&mcp.url, true, "echo");
    let prefix = with_root_certificate(mcp.certificate.clone(), async {
        let response = router
            .oneshot(
                http::Request::post("/v1/messages")
                    .header(http::header::CONTENT_TYPE, "application/json")
                    .header("x-api-key", "test-key")
                    .header("anthropic-beta", "mcp-client-2025-11-20")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut frames = response.into_body().into_data_stream();
        let prefix = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut prefix = String::new();
            while !prefix.contains("mcp_tool_use") {
                let frame = frames.next().await.expect("live MCP frame").unwrap();
                prefix.push_str(std::str::from_utf8(&frame).unwrap());
            }
            prefix
        })
        .await
        .expect("MCP call is delivered before round completion");
        drop(frames);
        prefix
    })
    .await
    .unwrap();
    assert!(!prefix.contains("event: message_stop"));
    assert!(!prefix.contains("mcp_tool_result"));
    assert_eq!(requests.lock().await.len(), 1);
    assert_eq!(call_count(&mcp).await, 0);
    task.abort();
    let _ = task.await;
    mcp.stop().await;
}

#[tokio::test]
async fn native_and_mcp_results_replay_together_without_new_execution() {
    let mcp = fixture::HttpsMcp::start().await;
    let (url, requests, task) = fixture::inference().await;
    let router = build_router_with_auth(
        common::test_state(&common::test_config(&url)).await,
        &ServerConfig::from_env(),
        None,
    );
    for stream in [false, true] {
        let mut body = request(&mcp.url, stream, "native_mcp");
        body["tools"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"web_search_20250305","name":"web_search","max_uses":1}));
        let before_calls = call_count(&mcp).await;
        let (status, response) = trusted_post(&router, "/v1/messages", &body, &mcp.certificate).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let content = blocks(&response, stream);
        for kind in [
            "mcp_tool_use",
            "mcp_tool_result",
            "server_tool_use",
            "web_search_tool_result",
        ] {
            assert!(content.iter().any(|block| block["type"] == kind), "{kind}: {content:?}");
        }
        let refused = content
            .iter()
            .find(|block| block["type"] == "web_search_tool_result")
            .unwrap();
        assert_eq!(refused["content"]["error_code"], "max_uses_exceeded");
        assert_eq!(call_count(&mcp).await, before_calls + 1);
        body["messages"].as_array_mut().unwrap().extend([
            json!({"role":"assistant","content":content}),
            json!({"role":"user","content":"continue"}),
        ]);
        for path in ["/v1/messages", "/v1/messages/count_tokens"] {
            let (status, response) = trusted_post(&router, path, &body, &mcp.certificate).await;
            assert_eq!(status, StatusCode::OK, "{path}: {response}");
            assert_eq!(call_count(&mcp).await, before_calls + 1);
            let captured = requests.lock().await;
            let history = captured.last().unwrap()["messages"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|message| message["content"].as_array().into_iter().flatten())
                .collect::<Vec<_>>();
            for (id, name) in [("call", "mcp__counter__echo"), ("search_call", "web_search")] {
                assert!(
                    history
                        .iter()
                        .any(|block| block["type"] == "tool_use" && block["id"] == id && block["name"] == name)
                );
                assert!(
                    history
                        .iter()
                        .any(|block| block["type"] == "tool_result" && block["tool_use_id"] == id)
                );
            }
            assert!(!history.iter().any(|block| matches!(
                block["type"].as_str(),
                Some("mcp_tool_use" | "mcp_tool_result" | "server_tool_use" | "web_search_tool_result")
            )));
        }
    }
    task.abort();
    let _ = task.await;
    mcp.stop().await;
}

#[tokio::test]
async fn truncated_calls_are_public_but_never_executed() {
    let mcp = fixture::HttpsMcp::start().await;
    let (url, requests, task) = fixture::inference().await;
    let router = build_router_with_auth(
        common::test_state(&common::test_config(&url)).await,
        &ServerConfig::from_env(),
        None,
    );
    for stream in [false, true] {
        for mode in ["truncated", "truncated_mixed"] {
            let mut body = request(&mcp.url, stream, mode);
            if mode == "truncated_mixed" {
                body["tools"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"name":"client_echo","input_schema":{"type":"object"}}));
            }
            let (status, response) = trusted_post(&router, "/v1/messages", &body, &mcp.certificate).await;
            assert_eq!(status, StatusCode::OK, "{response}");
            let content = if stream {
                let events = response
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .map(|data| serde_json::from_str::<Value>(data).unwrap())
                    .collect::<Vec<_>>();
                let terminal = events.iter().find(|event| event["type"] == "message_delta").unwrap();
                assert_eq!(terminal["delta"]["stop_reason"], "max_tokens");
                assert_eq!(terminal["usage"]["output_tokens"], 3);
                assert_eq!(events.iter().filter(|event| event["type"] == "message_stop").count(), 1);
                events
                    .into_iter()
                    .filter(|event| event["type"] == "content_block_start")
                    .map(|event| event["content_block"].clone())
                    .collect::<Vec<_>>()
            } else {
                let message: Value = serde_json::from_str(&response).unwrap();
                assert_eq!(message["stop_reason"], "max_tokens");
                assert_eq!(message["usage"]["output_tokens"], 3);
                message["content"].as_array().unwrap().clone()
            };
            let call = content.iter().find(|block| block["type"] == "mcp_tool_use");
            if mode == "truncated" {
                let call = call.expect("a pure truncated MCP call remains visible");
                assert_eq!(call["server_name"], "counter");
                assert_eq!(call["name"], "echo");
            } else {
                assert!(call.is_none(), "a truncated mixed call cannot advertise pending MCP");
                let replayed_content = response_content(&response, stream, "max_tokens");
                for resume_stream in [false, true] {
                    let mut continuation = body.clone();
                    continuation["stream"] = json!(resume_stream);
                    continuation["messages"].as_array_mut().unwrap().extend([
                        json!({"role":"assistant","content":replayed_content}),
                        json!({"role":"user","content":[
                            {"type":"tool_result","tool_use_id":"client","content":"client output"}
                        ]}),
                    ]);
                    let (status, response) =
                        trusted_post(&router, "/v1/messages", &continuation, &mcp.certificate).await;
                    assert_eq!(status, StatusCode::OK, "{response}");
                    assert!(!response.contains("mcp_tool_result"), "{response}");
                    assert_eq!(call_count(&mcp).await, 0);
                }
            }
            assert!(!content.iter().any(|block| block["type"] == "mcp_tool_result"));
            assert_eq!(
                content.iter().any(|block| block["name"] == "client_echo"),
                mode == "truncated_mixed"
            );
        }
    }
    assert_eq!(requests.lock().await.len(), 8);
    assert!(
        !mcp.observations()
            .await
            .iter()
            .any(|entry| entry["method"] == "tools/call")
    );
    task.abort();
    let _ = task.await;
    mcp.stop().await;
}

#[tokio::test]
async fn malformed_streams_never_dispatch_mcp_calls() {
    let mcp = fixture::HttpsMcp::start().await;
    let (url, requests, task) = fixture::inference().await;
    let router = build_router_with_auth(
        common::test_state(&common::test_config(&url)).await,
        &ServerConfig::from_env(),
        None,
    );
    for mode in [
        "missing_stop",
        "open_block",
        "missing_start",
        "duplicate_block",
        "delta_after_stop",
        "mixed_bad_input",
    ] {
        let mut body = request(&mcp.url, true, mode);
        if mode == "mixed_bad_input" {
            body["tools"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name":"client_echo","input_schema":{"type":"object"}}));
        }
        let (status, response) = trusted_post(&router, "/v1/messages", &body, &mcp.certificate).await;
        assert_eq!(status, StatusCode::OK);
        assert!(response.contains("event: error"), "{mode}: {response}");
        assert!(!response.contains("event: message_stop"), "{mode}: {response}");
        assert!(!response.contains("mcp_tool_result"), "{mode}: {response}");
    }
    let mut malformed_json = request(&mcp.url, false, "mixed_bad_input");
    malformed_json["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"client_echo","input_schema":{"type":"object"}}));
    let (status, response) = trusted_post(&router, "/v1/messages", &malformed_json, &mcp.certificate).await;
    assert!(status.is_server_error(), "{status}: {response}");
    let error: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(error["type"], "error");
    assert_eq!(error["error"]["type"], "api_error");
    assert!(error["error"]["message"].as_str().unwrap().contains("pending MCP"));
    assert_eq!(
        requests.lock().await.len(),
        7,
        "one initial inference per malformed response"
    );
    assert!(
        !mcp.observations()
            .await
            .iter()
            .any(|entry| entry["method"] == "tools/call")
    );
    task.abort();
    let _ = task.await;
    mcp.stop().await;
}

/// Reconstruct the actual client-visible message, including fragmented MCP arguments.
fn response_content(response: &str, stream: bool, stop_reason: &str) -> Vec<Value> {
    if !stream {
        let response: Value = serde_json::from_str(response).unwrap();
        assert_eq!(response["stop_reason"], stop_reason);
        assert_eq!(response["usage"]["input_tokens"], 2);
        assert_eq!(response["usage"]["output_tokens"], 3);
        return response["content"].as_array().unwrap().clone();
    }
    let mut blocks = std::collections::BTreeMap::new();
    let mut inputs = std::collections::HashMap::<u64, String>::new();
    let mut stops = std::collections::HashSet::new();
    let mut terminal = false;
    let mut started = false;
    let mut delta = false;
    for event in response
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str::<Value>(data).unwrap())
    {
        match event["type"].as_str().unwrap() {
            "message_start" => {
                assert!(!started);
                started = true;
                assert_eq!(event["message"]["usage"]["input_tokens"], 2);
            }
            "content_block_start" => {
                assert!(
                    blocks
                        .insert(event["index"].as_u64().unwrap(), event["content_block"].clone())
                        .is_none()
                );
            }
            "content_block_delta" => {
                let index = event["index"].as_u64().unwrap();
                match event["delta"]["type"].as_str().unwrap() {
                    "input_json_delta" => inputs
                        .entry(index)
                        .or_default()
                        .push_str(event["delta"]["partial_json"].as_str().unwrap()),
                    "text_delta" => {
                        let block = blocks.get_mut(&index).unwrap();
                        let text = format!(
                            "{}{}",
                            block["text"].as_str().unwrap_or_default(),
                            event["delta"]["text"].as_str().unwrap()
                        );
                        block["text"] = json!(text);
                    }
                    other => panic!("unexpected delta {other}"),
                }
            }
            "content_block_stop" => {
                assert!(stops.insert(event["index"].as_u64().unwrap()));
            }
            "message_stop" => {
                assert!(started && delta);
                assert!(!terminal);
                terminal = true;
            }
            "message_delta" => {
                assert!(!delta);
                delta = true;
                assert_eq!(event["delta"]["stop_reason"], stop_reason);
                assert_eq!(event["usage"]["output_tokens"], 3);
            }
            "error" => panic!("unexpected stream error: {event}"),
            _ => {}
        }
    }
    assert!(terminal);
    assert_eq!(blocks.len(), stops.len());
    assert_eq!(
        blocks.keys().copied().collect::<Vec<_>>(),
        (0..blocks.len() as u64).collect::<Vec<_>>()
    );
    for (index, input) in inputs {
        blocks.get_mut(&index).unwrap()["input"] = serde_json::from_str(&input).unwrap();
    }
    blocks.into_values().collect()
}

async fn call_count(mcp: &fixture::HttpsMcp) -> usize {
    mcp.observations()
        .await
        .iter()
        .filter(|entry| entry["method"] == "tools/call")
        .count()
}

fn message_id(response: &str, stream: bool) -> Value {
    if stream {
        response
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|event| event["type"] == "message_start")
            .unwrap()["message"]["id"]
            .clone()
    } else {
        serde_json::from_str::<Value>(response).unwrap()["id"].clone()
    }
}

#[tokio::test]
async fn thread_continuation_replays_pending_mcp_from_its_checkpoint() {
    let mcp = fixture::HttpsMcp::start().await;
    let (url, requests, task) = fixture::inference().await;
    let (database_url, _database) = messages_database::database().await;
    let pool = create_pool_with_schema(Some(&database_url)).await.unwrap();
    let mut state = common::test_state(&common::test_config(&url)).await;
    Arc::make_mut(&mut state.exec_ctx).messages.threads = MessagesThreadStore::new(pool);
    let router = build_router_with_auth(state, &ServerConfig::from_env(), None);
    for stream in [false, true] {
        let mut create = request(&mcp.url, stream, "mixed");
        create["thread"] = json!({"type":"create"});
        create["tools"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"client_echo","input_schema":{"type":"object"}}));
        let before_calls = call_count(&mcp).await;
        let (status, response) = trusted_post(&router, "/v1/messages", &create, &mcp.certificate).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(
            response_content(&response, stream, "tool_use")[0]["type"],
            "mcp_tool_use"
        );
        assert_eq!(call_count(&mcp).await, before_calls);

        let mut next = json!({"model":"mixed","max_tokens":128,"stream":!stream,
            "thread":{"type":"continue","previous_message_id":message_id(&response, stream)},
            "mcp_servers":create["mcp_servers"],
            "messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"client","content":"client output"}]}]});
        let (status, response) = trusted_post(&router, "/v1/messages", &next, &mcp.certificate).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let content = response_content(&response, !stream, "end_turn");
        assert_eq!(content[0]["type"], "mcp_tool_result");
        assert_eq!(content[0]["tool_use_id"], "call");
        assert_eq!(
            content[0]["content"][0]["text"],
            format!("fixture output: {}", fixture::MIXED_TEXT)
        );
        assert_eq!(call_count(&mcp).await, before_calls + 1);

        next["thread"]["previous_message_id"] = message_id(&response, !stream);
        next["messages"] = json!([{"role":"user","content":"continue"}]);
        let (status, response) = trusted_post(&router, "/v1/messages", &next, &mcp.certificate).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response_content(&response, !stream, "end_turn")[0]["type"], "text");
        assert_eq!(call_count(&mcp).await, before_calls + 1);
    }
    let captured = requests.lock().await;
    assert_eq!(captured.len(), 6);
    assert!(
        captured
            .iter()
            .all(|request| request.get("thread").is_none() && request.get("mcp_servers").is_none())
    );
    task.abort();
    let _ = task.await;
    mcp.stop().await;
}

#[tokio::test]
async fn a_turn_of_mcp_calls_out_of_rounds_pauses() {
    let mcp = fixture::HttpsMcp::start().await;
    let (url, _requests, task) = fixture::inference().await;
    let router = build_router_with_auth(
        common::test_state(&common::test_config(&url)).await,
        &ServerConfig::from_env(),
        None,
    );
    for stream in [false, true] {
        let before_calls = call_count(&mcp).await;
        let body = request(&mcp.url, stream, "endless_calls");
        let (status, response) = trusted_post(&router, "/v1/messages", &body, &mcp.certificate).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert!(response.contains("pause_turn"), "{response}");
        assert_eq!(response.matches("\"mcp_tool_result\"").count(), 10, "{response}");
        assert_eq!(call_count(&mcp).await, before_calls + 10);
    }
    task.abort();
    let _ = task.await;
    mcp.stop().await;
}

#[tokio::test]
async fn mixed_calls_wait_for_client_output_before_executing_mcp() {
    let mcp = fixture::HttpsMcp::start().await;
    let (url, requests, task) = fixture::inference().await;
    let router = build_router_with_auth(
        common::test_state(&common::test_config(&url)).await,
        &ServerConfig::from_env(),
        None,
    );
    // Include transport changes between initial response and continuation.
    for initial_stream in [false, true] {
        for stream in [false, true] {
            let mut body = request(&mcp.url, initial_stream, "mixed");
            body["tools"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name":"client_echo","input_schema":{"type":"object"}}));
            body["tool_choice"] = json!({"type":"any","disable_parallel_tool_use":false,"extension":"preserved"});
            let before_calls = call_count(&mcp).await;
            let (status, response) = trusted_post(&router, "/v1/messages", &body, &mcp.certificate).await;
            assert_eq!(status, StatusCode::OK, "{response}");
            let content = response_content(&response, initial_stream, "tool_use");
            assert_eq!(
                content
                    .iter()
                    .map(|block| block["type"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["mcp_tool_use", "tool_use"]
            );
            assert_eq!(content[0]["input"], json!({"text":fixture::MIXED_TEXT}));
            assert_eq!(
                call_count(&mcp).await,
                before_calls,
                "initial mixed response must not execute MCP"
            );
            body["stream"] = json!(stream);
            body["messages"].as_array_mut().unwrap().extend([
                json!({"role":"assistant","content":content}),
                json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"client","content":"client output"}]}),
            ]);
            let before = requests.lock().await.len();
            let (status, response) = trusted_post(&router, "/v1/messages", &body, &mcp.certificate).await;
            assert_eq!(status, StatusCode::OK, "{response}");
            assert_eq!(call_count(&mcp).await, before_calls + 1);
            let continued = response_content(&response, stream, "end_turn");
            assert_eq!(
                continued
                    .iter()
                    .map(|block| block["type"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["mcp_tool_result", "text"]
            );
            assert_eq!(continued[0]["tool_use_id"], "call");
            assert_eq!(continued[0]["is_error"], false);
            assert_eq!(
                continued[0]["content"][0]["text"],
                format!("fixture output: {}", fixture::MIXED_TEXT)
            );
            {
                let captured = requests.lock().await;
                assert_eq!(captured.len(), before + 1);
                assert_eq!(
                    captured.last().unwrap()["tool_choice"],
                    json!({"type":"auto","disable_parallel_tool_use":false,"extension":"preserved"})
                );
                let history = captured.last().unwrap()["messages"].as_array().unwrap();
                assert_eq!(history.len(), 3);
                assert_eq!(history[1]["content"][0]["name"], "mcp__counter__echo");
                assert_eq!(history[1]["content"][1]["name"], "client_echo");
                assert_eq!(history[2]["content"][0]["tool_use_id"], "client");
                assert_eq!(history[2]["content"][1]["tool_use_id"], "call");
            }
            body["messages"].as_array_mut().unwrap().extend([
                json!({"role":"assistant","content":continued}),
                json!({"role":"user","content":"continue"}),
            ]);
            let (status, response) = trusted_post(&router, "/v1/messages", &body, &mcp.certificate).await;
            assert_eq!(status, StatusCode::OK, "{response}");
            assert_eq!(
                call_count(&mcp).await,
                before_calls + 1,
                "completed history must not execute MCP again"
            );
            assert!(
                !response_content(&response, stream, "end_turn")
                    .iter()
                    .any(|block| block["type"] == "mcp_tool_result")
            );
        }
    }
    task.abort();
    let _ = task.await;
    mcp.stop().await;
}

#[tokio::test]
async fn invalid_mixed_continuations_never_execute_mcp_or_start_inference() {
    let mcp = fixture::HttpsMcp::start().await;
    let (url, requests, task) = fixture::inference().await;
    let router = build_router_with_auth(
        common::test_state(&common::test_config(&url)).await,
        &ServerConfig::from_env(),
        None,
    );
    for stream in [false, true] {
        for mode in [
            "missing",
            "wrong_id",
            "duplicate",
            "text",
            "removed",
            "disabled",
            "bad_input",
            "old_pending",
            "duplicate_mcp_id",
            "wrong_role",
            "text_before_result",
        ] {
            let mut body = request(&mcp.url, stream, "mixed");
            body["tools"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name":"client_echo","input_schema":{"type":"object"}}));
            body["messages"].as_array_mut().unwrap().extend([
                json!({"role":"assistant","content":[
                    {"type":"mcp_tool_use","id":"call","server_name":"counter","name":"echo","input":{"text":"hello"}},
                    {"type":"tool_use","id":"client","name":"client_echo","input":{}}
                ]}),
                json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"client","content":"client output"}]}),
            ]);
            match mode {
                "missing" => body["messages"][2]["content"] = json!([]),
                "wrong_id" => body["messages"][2]["content"][0]["tool_use_id"] = json!("wrong"),
                "duplicate" => {
                    let result = body["messages"][2]["content"][0].clone();
                    body["messages"][2]["content"].as_array_mut().unwrap().push(result);
                }
                "text" => body["messages"][2]["content"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"type":"text","text":"extra"})),
                "removed" => {
                    body.as_object_mut().unwrap().remove("mcp_servers");
                    body["tools"]
                        .as_array_mut()
                        .unwrap()
                        .retain(|tool| tool["type"] != "mcp_toolset");
                }
                "disabled" => body["tools"][1]["configs"]["echo"]["enabled"] = json!(false),
                "bad_input" => body["messages"][1]["content"][0]["input"] = json!("broken"),
                "duplicate_mcp_id" => {
                    let call = body["messages"][1]["content"][0].clone();
                    body["messages"][1]["content"].as_array_mut().unwrap().push(call);
                }
                "wrong_role" => body["messages"][2]["role"] = json!("assistant"),
                "text_before_result" => body["messages"][2]["content"]
                    .as_array_mut()
                    .unwrap()
                    .insert(0, json!({"type":"text","text":"extra"})),
                "old_pending" => body["messages"].as_array_mut().unwrap().extend([
                    json!({"role":"assistant","content":"another turn"}),
                    json!({"role":"user","content":"continue"}),
                ]),
                _ => unreachable!(),
            }
            let before = requests.lock().await.len();
            let (status, response) = trusted_post(&router, "/v1/messages", &body, &mcp.certificate).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{mode}: {response}");
            assert_eq!(requests.lock().await.len(), before, "{mode}");
            assert_eq!(call_count(&mcp).await, 0, "{mode}");
        }
    }
    task.abort();
    let _ = task.await;
    mcp.stop().await;
}

#[tokio::test]
async fn multiple_pending_calls_resume_in_order_with_failures_and_complete_client_results() {
    let mcp = fixture::HttpsMcp::start().await;
    let (url, requests, task) = fixture::inference().await;
    let router = build_router_with_auth(
        common::test_state(&common::test_config(&url)).await,
        &ServerConfig::from_env(),
        None,
    );
    for stream in [false, true] {
        let mut body = request(&mcp.url, stream, "mixed");
        for name in ["client_echo", "client_other"] {
            body["tools"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name":name,"input_schema":{"type":"object"}}));
        }
        body["messages"].as_array_mut().unwrap().extend([
            json!({"role":"assistant","content":[
                {"type":"mcp_tool_use","id":"call","server_name":"counter","name":"echo","input":{"text":"first"}},
                {"type":"tool_use","id":"client","name":"client_echo","input":{}},
                {"type":"mcp_tool_use","id":"failure","server_name":"counter","name":"fail","input":{"text":"second"}},
                {"type":"tool_use","id":"client2","name":"client_other","input":{}}
            ]}),
            json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"client","content":"one"}]}),
        ]);
        let before = call_count(&mcp).await;
        let (status, response) = trusted_post(&router, "/v1/messages", &body, &mcp.certificate).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "partial client results: {response}");
        assert_eq!(call_count(&mcp).await, before);
        body["messages"][2]["content"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"tool_result","tool_use_id":"client2","content":"two","is_error":true}));
        let (status, response) = trusted_post(&router, "/v1/messages", &body, &mcp.certificate).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(call_count(&mcp).await, before + 2);
        let content = response_content(&response, stream, "end_turn");
        assert_eq!(content.len(), 3);
        assert_eq!(content[0]["type"], "mcp_tool_result");
        assert_eq!(content[0]["tool_use_id"], "call");
        assert_eq!(content[0]["is_error"], false);
        assert_eq!(content[1]["type"], "mcp_tool_result");
        assert_eq!(content[1]["tool_use_id"], "failure");
        assert_eq!(content[1]["is_error"], true);
        let captured = requests.lock().await;
        let results = captured.last().unwrap()["messages"][2]["content"].as_array().unwrap();
        assert_eq!(
            results
                .iter()
                .map(|result| result["tool_use_id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["client", "client2", "call", "failure"]
        );
        assert_eq!(results[1]["is_error"], true);
        assert_eq!(results[3]["is_error"], true);
    }
    task.abort();
    let _ = task.await;
    mcp.stop().await;
}

#[tokio::test]
async fn legacy_mcp_configuration_and_history_stay_upstream() {
    let mcp = fixture::HttpsMcp::start().await;
    let (url, requests, task) = fixture::inference().await;
    let router = build_router_with_auth(
        common::test_state(&common::test_config(&url)).await,
        &ServerConfig::from_env(),
        None,
    );

    for (path, stream) in [
        ("/v1/messages", false),
        ("/v1/messages", true),
        ("/v1/messages/count_tokens", false),
    ] {
        let mut body = request(&mcp.url, stream, "echo");
        body["mcp_servers"][0]["tool_configuration"] = json!({"enabled":false, "allowed_tools":["fail"]});
        body.as_object_mut().unwrap().remove("tools");
        body["messages"].as_array_mut().unwrap().extend([
            json!({"role":"assistant","content":[
                {"type":"mcp_tool_use","id":"prior","name":"echo","server_name":"counter","input":{"text":"prior"}},
                {"type":"mcp_tool_result","tool_use_id":"prior","content":"prior","is_error":false}
            ]}),
            json!({"role":"user","content":"continue"}),
        ]);
        if path.ends_with("count_tokens") {
            body.as_object_mut().unwrap().remove("max_tokens");
        }
        let response = router
            .clone()
            .oneshot(
                http::Request::post(path)
                    .header(http::header::CONTENT_TYPE, "application/json")
                    .header("x-api-key", "test-key")
                    .header("anthropic-beta", "mcp-client-2025-04-04")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let captured = requests.lock().await;
        assert_eq!(captured.last(), Some(&body));
    }
    assert!(mcp.observations().await.is_empty());
    task.abort();
    let _ = task.await;
    mcp.stop().await;
}

#[tokio::test]
async fn local_mcp_rejects_mixed_legacy_configuration_before_discovery() {
    let mcp = fixture::HttpsMcp::start().await;
    let (url, requests, task) = fixture::inference().await;
    let router = build_router_with_auth(
        common::test_state(&common::test_config(&url)).await,
        &ServerConfig::from_env(),
        None,
    );
    for (path, stream) in [
        ("/v1/messages", false),
        ("/v1/messages", true),
        ("/v1/messages/count_tokens", false),
    ] {
        let mut body = request(&mcp.url, stream, "echo");
        body["mcp_servers"][0]["tool_configuration"] = json!({"enabled":false, "allowed_tools":["fail"]});
        if path.ends_with("count_tokens") {
            body.as_object_mut().unwrap().remove("max_tokens");
        }
        let (status, response) = trusted_post(&router, path, &body, &mcp.certificate).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
        assert!(response.contains("tool_configuration"), "{response}");
    }
    assert!(requests.lock().await.is_empty());
    assert!(mcp.observations().await.is_empty());
    task.abort();
    let _ = task.await;
    mcp.stop().await;
}

#[tokio::test]
async fn local_mcp_validates_required_messages_fields_before_discovery() {
    let mcp = fixture::HttpsMcp::start().await;
    let (url, requests, task) = fixture::inference().await;
    let router = build_router_with_auth(
        common::test_state(&common::test_config(&url)).await,
        &ServerConfig::from_env(),
        None,
    );

    for (path, stream) in [
        ("/v1/messages", false),
        ("/v1/messages", true),
        ("/v1/messages/count_tokens", false),
    ] {
        for field in ["model", "messages"] {
            let mut body = request(&mcp.url, stream, "echo");
            let object = body.as_object_mut().unwrap();
            object.remove(field);
            if path.ends_with("count_tokens") {
                object.remove("max_tokens");
            }
            let (status, response) = trusted_post(&router, path, &body, &mcp.certificate).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path} without {field}: {response}");
            assert!(response.contains(field), "{response}");
        }
    }
    assert!(
        requests.lock().await.is_empty(),
        "invalid input must not reach the upstream"
    );
    assert!(
        mcp.observations().await.is_empty(),
        "invalid input must not reach the MCP server"
    );
    task.abort();
    let _ = task.await;
    mcp.stop().await;
}
