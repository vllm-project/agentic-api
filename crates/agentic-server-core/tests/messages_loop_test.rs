//! Acceptance test for the Messages-native gateway tool loop (#115, non-streaming).
//!
//! Drives `run_messages_loop` against a mock vLLM `/v1/messages` upstream that
//! replays the recorded #123 cassette (turn 0: model emits a `web_search`
//! `tool_use`; turn 1: final text after the fed-back `tool_result`) and a mock
//! You.com search backend. Asserts the gateway tool is executed server-side,
//! hidden from the client, and only the final assistant message surfaces.
//!
//! The #123 cassette records real vLLM `/v1/messages` upstream turns — exactly
//! what this loop consumes — so replaying it is a faithful acceptance test, not
//! a hand-authored mock.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use agentic_core::executor::{
    ConversationHandler, ExecutionContext, ExecutorResult, MessagesUpstream, ResponseHandler, run_messages_loop,
};
use agentic_core::storage::{ConversationStore, ResponseStore};
use agentic_core::test_support::TestContext;
use agentic_core::tool::messages::GatewayToolMap;
use agentic_core::tool::registry_tools;
use agentic_core::tool::{ToolRegistry, WebSearchHandler};
use agentic_core::types::messages::ToolParam;
use agentic_core::types::messages::tool_seam::NATIVE_WEB_SEARCH_VERSIONS;
use axum::extract::State;
use axum::http::Uri;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

mod messages_round_cases;
mod support;

#[tokio::test]
async fn json_round_decisions_preserve_execution_history_and_terminal_policy() {
    for mut case in messages_round_cases::cases() {
        case.content
            .insert(0, serde_json::json!({"type":"text", "text":"proof", "citations":[{}]}));
        let message = case.message();
        let (vllm_url, upstream, _v) =
            spawn_mock_vllm_messages(vec![message, messages_round_cases::final_message()]).await;
        let (search_url, mut captured, _s) = spawn_mock_search().await;
        let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
        let request = case.request(false);
        let tools = serde_json::from_value(request["tools"].clone()).unwrap();
        let registry = build_tool_registry(&tools, &exec_ctx).await;
        let result = run_test_messages_loop(request, &registry, &exec_ctx).await.unwrap();
        assert_eq!(
            upstream.calls.load(Ordering::SeqCst),
            1 + case.searches,
            "{}",
            case.label
        );
        let mut searches = Vec::new();
        while let Ok(search) = captured.try_recv() {
            searches.push(search);
        }
        assert_eq!(searches.len(), case.searches, "{}", case.label);
        assert_eq!(result["stop_reason"].as_str(), case.visible_stop, "{}", case.label);
        let visible = result["content"].as_array().unwrap();
        assert!(
            !visible.iter().any(|block| block["name"] == "web_search"),
            "{}",
            case.label
        );
        assert_eq!(
            visible.iter().any(|block| block["id"] == "c1"),
            case.client,
            "{}",
            case.label
        );
        if case.searches == 1 {
            assert_eq!(searches[0].body["query"], "rust \"你好\"\nrelease", "{}", case.label);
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
            assert_eq!(result["usage"]["input_tokens"], 12, "{}", case.label);
            assert_eq!(result["usage"]["output_tokens"], 5, "{}", case.label);
        }
    }
}

const CASSETTE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/cassettes/messages/messages-web-search-Qwen-Qwen3-30B-A3B-FP8-nonstreaming.yaml"
);

/// Load the recorded assistant response bodies (one per turn) from a cassette.
fn cassette_turn_bodies() -> Vec<Value> {
    cassette_bodies_at(CASSETTE)
}

fn cassette_bodies_at(path: &str) -> Vec<Value> {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    let doc: Value = serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("parse {path}: {e}"));
    doc["turns"]
        .as_array()
        .expect("turns array")
        .iter()
        .map(|t| t["response"]["body"].clone())
        .collect()
}

const MULTIROUND_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/cassettes/messages_multiround");
const CLAUDE_CODE_CACHE_CONTROL_REQUEST: &str = include_str!("fixtures/claude-code-cache-control-request.json");

/// Mock vLLM `/v1/messages` — serves the recorded response bodies in order and
/// records each request body it received (to assert the loop fed the
/// `tool_result` back on round 2).
#[derive(Clone)]
struct UpstreamState {
    bodies: Arc<Vec<Value>>,
    calls: Arc<AtomicUsize>,
    requests: Arc<tokio::sync::Mutex<Vec<Value>>>,
}

async fn spawn_mock_vllm_messages(bodies: Vec<Value>) -> (String, UpstreamState, tokio::task::JoinHandle<()>) {
    let state = UpstreamState {
        bodies: Arc::new(bodies),
        calls: Arc::new(AtomicUsize::new(0)),
        requests: Arc::new(tokio::sync::Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .route(
            "/v1/messages",
            post(|State(st): State<UpstreamState>, Json(req): Json<Value>| async move {
                let n = st.calls.fetch_add(1, Ordering::SeqCst);
                st.requests.lock().await.push(req);
                let body = st.bodies.get(n).cloned().unwrap_or_else(|| {
                    serde_json::json!({"type": "error", "error": {"type": "api_error", "message": "mock exhausted"}})
                });
                Json(body)
            }),
        )
        .with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    (format!("http://{addr}"), state, handle)
}

struct CapturedSearch {
    body: Value,
}

async fn recv_search(captured: &mut mpsc::UnboundedReceiver<CapturedSearch>, expectation: &str) -> CapturedSearch {
    tokio::time::timeout(std::time::Duration::from_secs(5), captured.recv())
        .await
        .unwrap_or_else(|_| panic!("{expectation}: timed out after 5 seconds"))
        .unwrap_or_else(|| panic!("{expectation}: mock server stopped before receiving a request"))
}

fn query_params_as_json(uri: &Uri) -> Value {
    let mut params = serde_json::Map::new();
    for (key, value) in url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes()) {
        let value = if let Ok(number) = value.parse::<u64>() {
            Value::from(number)
        } else {
            Value::String(value.into_owned())
        };
        let key = key.into_owned();
        match params.remove(&key) {
            None => {
                params.insert(key, value);
            }
            Some(Value::Array(mut values)) => {
                values.push(value);
                params.insert(key, Value::Array(values));
            }
            Some(previous) => {
                params.insert(key, Value::Array(vec![previous, value]));
            }
        }
    }
    Value::Object(params)
}

/// Mock You.com search backend the `web_search` executor calls. Uses an
/// unbounded channel so a test that doesn't drain captures (e.g. the max-rounds
/// cap, which fires ~10 searches) never blocks the handler.
async fn spawn_mock_search() -> (
    String,
    mpsc::UnboundedReceiver<CapturedSearch>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/v1/search",
            get(
                |State(tx): State<mpsc::UnboundedSender<CapturedSearch>>, uri: Uri| async move {
                    let body = query_params_as_json(&uri);
                    let _ = tx.send(CapturedSearch { body });
                    Json(serde_json::json!({
                        "results": {"web": [{"url": "https://www.rust-lang.org/", "title": "Rust",
                            "description": "d", "snippets": ["Rust 1.89.0 is the latest stable release."]}], "news": []},
                        "metadata": {"query": "q", "search_uuid": "s1", "latency": 0.1}
                    }))
                },
            ),
        )
        .with_state(tx);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    (format!("http://{addr}"), rx, handle)
}

/// Search backend that always 500s — drives a gateway tool dispatch failure (E5).
async fn spawn_failing_search() -> (String, mpsc::Receiver<()>, tokio::task::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel(8);
    let app = Router::new()
        .route(
            "/v1/search",
            get(|State(tx): State<mpsc::Sender<()>>| async move {
                let _ = tx.send(()).await;
                (http::StatusCode::INTERNAL_SERVER_ERROR, "search backend down")
            }),
        )
        .with_state(tx);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    (format!("http://{addr}"), rx, handle)
}

#[allow(clippy::result_large_err)]
async fn build_exec_ctx(vllm_url: &str, search_url: &str) -> ExecutionContext {
    let pool = support::setup_pool().await;
    let conv = ConversationHandler::new(ConversationStore::new(Arc::clone(&pool)));
    let resp = ResponseHandler::new(ResponseStore::new(pool));
    let client = Arc::new(reqwest::Client::new());
    TestContext::new(vllm_url.to_owned())
        .handlers(conv, resp)
        .client(Arc::clone(&client))
        .gateway_executor(Arc::new(WebSearchHandler::with_api_key(
            client,
            "test-key".to_owned(),
            search_url,
        )))
        .build()
        .await
}

async fn build_tool_registry(tools: &Vec<ToolParam>, exec_ctx: &ExecutionContext) -> ToolRegistry {
    let mut registry_tool_params = registry_tools(
        Some(tools),
        &exec_ctx.messages.gateway_tools,
        &exec_ctx.messages.upstream_server_tools,
        &[],
    )
    .expect("valid declarations");
    let mut gateway_executors = exec_ctx.gateway_executors.clone();
    ToolRegistry::build_with_handlers(&mut registry_tool_params, &mut gateway_executors)
        .await
        .unwrap()
}

#[allow(clippy::result_large_err)]
async fn run_test_messages_loop(
    request: Value,
    registry: &ToolRegistry,
    exec_ctx: &ExecutionContext,
) -> ExecutorResult<Value> {
    let upstream = MessagesUpstream::new(&exec_ctx.llm_base_url, None, reqwest::header::HeaderMap::new());
    run_messages_loop(
        agentic_core::test_support::messages_context(request)?,
        registry,
        exec_ctx,
        &upstream,
    )
    .await
    .map(|response| response.body)
}

fn web_search_request() -> Value {
    serde_json::json!({
        "model": "qwen3",
        "max_tokens": 1024,
        "stream": false,
        "messages": [{"role": "user", "content": "What is the latest stable Rust release? Use web_search."}],
        "tools": [{"name": "web_search", "description": "Search the web.",
            "input_schema": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}}]
    })
}

#[tokio::test]
async fn messages_loop_hides_gateway_tool_and_surfaces_final_text() {
    let (vllm_url, upstream, _v) = spawn_mock_vllm_messages(cassette_turn_bodies()).await;
    let (search_url, mut captured, _s) = spawn_mock_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;

    let request = web_search_request();
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let registry = build_tool_registry(&tools, &exec_ctx).await;

    let result = run_test_messages_loop(request, &registry, &exec_ctx)
        .await
        .expect("loop runs");

    // The gateway executed the web_search server-side.
    let search = recv_search(&mut captured, "search backend hit").await;
    assert!(search.body.get("query").is_some(), "web_search dispatched with a query");

    // Two upstream rounds, and round 2 carried the fed-back tool_result.
    assert_eq!(
        upstream.calls.load(Ordering::SeqCst),
        2,
        "one tool round + one final round"
    );
    let reqs = upstream.requests.lock().await;
    let round2_msgs = reqs[1]["messages"].as_array().expect("round-2 messages");
    let has_tool_result = round2_msgs.iter().any(|m| {
        m["content"]
            .as_array()
            .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool_result"))
    });
    assert!(has_tool_result, "round 2 fed the tool_result back to the model");

    // Hide-the-call: the returned message has NO tool_use block — only the final
    // thinking/text the client should see.
    let content = result["content"].as_array().expect("final content");
    assert!(
        !content.iter().any(|b| b["type"] == "tool_use"),
        "gateway tool_use must be hidden: {content:?}"
    );
    let text: String = content
        .iter()
        .filter(|b| b["type"] == "text")
        .map(|b| b["text"].as_str().unwrap_or_default())
        .collect();
    assert!(text.contains("1.89.0"), "final answer surfaces: {text}");
    assert_eq!(result["stop_reason"], "end_turn");
}

#[tokio::test]
async fn native_web_search_applies_domain_and_location_configuration() {
    let (vllm_url, _upstream, _v) = spawn_mock_vllm_messages(cassette_turn_bodies()).await;
    let (search_url, mut captured, _s) = spawn_mock_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
    let request = serde_json::json!({
        "model": "qwen3", "max_tokens": 1024, "stream": false,
        "messages": [{"role": "user", "content": "Search Rust's official site."}],
        "tools": [{
            "type": "web_search_20250305",
            "name": "web_search",
            "allowed_domains": ["rust-lang.org"],
            "user_location": {"type": "approximate", "country": "ca"}
        }]
    });
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let registry = build_tool_registry(&tools, &exec_ctx).await;

    let transport = MessagesUpstream::new(&exec_ctx.llm_base_url, None, reqwest::header::HeaderMap::new());
    let ctx = agentic_core::test_support::messages_context(request).expect("request context");
    run_messages_loop(ctx, &registry, &exec_ctx, &transport)
        .await
        .expect("loop runs");

    let search = recv_search(&mut captured, "search backend hit").await;
    assert_eq!(search.body["include_domains"], "rust-lang.org");
    assert_eq!(search.body["country"], "CA");
}

/// Every native web-search version the gateway executes runs as the basic
/// search (#419): a later version that permits direct calls carries its domain
/// list and location to the search backend, its later-version setting is
/// accepted, and the upstream sees the same function tool as for
/// `web_search_20250305`.
#[tokio::test]
async fn every_native_web_search_version_runs_as_the_basic_search() {
    let mut upstream_tools = Vec::new();
    for version in NATIVE_WEB_SEARCH_VERSIONS {
        let tool_type = version.type_name;
        for (domain_field, backend_field) in [
            ("allowed_domains", "include_domains"),
            ("blocked_domains", "exclude_domains"),
        ] {
            let (vllm_url, upstream, _v) = spawn_mock_vllm_messages(cassette_turn_bodies()).await;
            let (search_url, mut captured, _s) = spawn_mock_search().await;
            let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
            let mut tool = serde_json::json!({
                "type": tool_type,
                "name": "web_search",
                "allowed_callers": ["direct"],
                "user_location": {"type": "approximate", "country": "ca"}
            });
            tool[domain_field] = serde_json::json!(["rust-lang.org"]);
            if version.response_inclusion {
                tool["response_inclusion"] = "excluded".into();
            }
            let request = serde_json::json!({
                "model": "qwen3", "max_tokens": 1024, "stream": false,
                "messages": [{"role": "user", "content": "Search Rust's official site."}],
                "tools": [tool]
            });
            let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
            let registry = build_tool_registry(&tools, &exec_ctx).await;

            let message = run_test_messages_loop(request, &registry, &exec_ctx)
                .await
                .unwrap_or_else(|error| panic!("{tool_type}: {error}"));

            let search = recv_search(&mut captured, tool_type).await;
            assert_eq!(search.body[backend_field], "rust-lang.org", "{tool_type}");
            assert_eq!(search.body["country"], "CA", "{tool_type}");
            assert_eq!(upstream.calls.load(Ordering::SeqCst), 2, "{tool_type}");
            let content = message["content"].as_array().expect("final content");
            assert!(
                !content.iter().any(|block| block["type"] == "tool_use"),
                "{tool_type}: {content:?}"
            );
            assert_eq!(message["stop_reason"], "end_turn", "{tool_type}");
            upstream_tools.push(upstream.requests.lock().await[0]["tools"].clone());
        }
    }
    assert!(
        upstream_tools[0][0].get("type").is_none() && upstream_tools[0][0].get("input_schema").is_some(),
        "the upstream sees an ordinary function tool: {:?}",
        upstream_tools[0]
    );
    assert!(
        upstream_tools.windows(2).all(|pair| pair[0] == pair[1]),
        "every version reaches the upstream as the same function tool: {upstream_tools:?}"
    );
}

#[tokio::test]
async fn native_web_search_applies_blocked_domains() {
    let (vllm_url, _upstream, _v) = spawn_mock_vllm_messages(cassette_turn_bodies()).await;
    let (search_url, mut captured, _s) = spawn_mock_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
    let request = serde_json::json!({
        "model": "qwen3", "max_tokens": 1024, "stream": false,
        "messages": [{"role": "user", "content": "Search outside an excluded site."}],
        "tools": [{
            "type": "web_search_20250305",
            "name": "web_search",
            "blocked_domains": ["example.com"]
        }]
    });
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let registry = build_tool_registry(&tools, &exec_ctx).await;

    let transport = MessagesUpstream::new(&exec_ctx.llm_base_url, None, reqwest::header::HeaderMap::new());
    let ctx = agentic_core::test_support::messages_context(request).expect("request context");
    run_messages_loop(ctx, &registry, &exec_ctx, &transport)
        .await
        .expect("loop runs");

    let search = recv_search(&mut captured, "search backend hit").await;
    assert_eq!(search.body["exclude_domains"], "example.com");
}

#[tokio::test]
async fn native_web_search_enforces_max_uses() {
    let round0 = serde_json::json!({
        "id": "m", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [
            {"type": "tool_use", "id": "t1", "name": "web_search", "input": {"query": "rust one"}},
            {"type": "tool_use", "id": "t2", "name": "web_search", "input": {"query": "rust two"}}
        ],
        "stop_reason": "tool_use", "usage": {"input_tokens": 5, "output_tokens": 3}
    });
    let round1 = serde_json::json!({
        "id": "m2", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "text", "text": "Done."}],
        "stop_reason": "end_turn", "usage": {"input_tokens": 5, "output_tokens": 3}
    });
    let (vllm_url, upstream, _v) = spawn_mock_vllm_messages(vec![round0, round1]).await;
    let (search_url, mut captured, _s) = spawn_mock_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
    let request = serde_json::json!({
        "model": "qwen3", "max_tokens": 1024, "stream": false,
        "messages": [{"role": "user", "content": "Search twice."}],
        "tools": [{"type": "web_search_20250305", "name": "web_search", "max_uses": 1}]
    });
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let registry = build_tool_registry(&tools, &exec_ctx).await;

    let transport = MessagesUpstream::new(&exec_ctx.llm_base_url, None, reqwest::header::HeaderMap::new());
    let ctx = agentic_core::test_support::messages_context(request).expect("request context");
    run_messages_loop(ctx, &registry, &exec_ctx, &transport)
        .await
        .expect("loop runs");

    recv_search(&mut captured, "first search runs").await;
    assert!(captured.try_recv().is_err(), "second search must not run");
    let requests = upstream.requests.lock().await;
    let results = requests[1]["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .and_then(|message| message["content"].as_array())
        .expect("tool results fed back");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["is_error"], false);
    assert_eq!(results[1]["is_error"], true);
    assert!(results[1]["content"].as_str().unwrap_or_default().contains("max_uses"));
}

fn search_call(id: &str, input: Value) -> Value {
    let mut call = serde_json::json!({"type": "tool_use", "id": id, "name": "web_search"});
    call["input"] = input;
    call
}

/// Run one native web-search request whose model turns are `turns` (each a list
/// of `tool_use` blocks) followed by a final answer. Returns the queries the
/// search backend received, sorted, and for every tool round the error text of
/// each fed-back result (`None` for a search that ran).
async fn native_search_outcomes(
    max_uses: Option<u64>,
    turns: &[Vec<Value>],
) -> (Vec<String>, Vec<Vec<Option<String>>>) {
    let mut bodies: Vec<Value> = turns
        .iter()
        .map(|calls| {
            serde_json::json!({
                "id": "m", "type": "message", "role": "assistant", "model": "qwen3", "content": calls,
                "stop_reason": "tool_use", "usage": {"input_tokens": 5, "output_tokens": 3}
            })
        })
        .collect();
    bodies.push(serde_json::json!({
        "id": "done", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "text", "text": "Done."}],
        "stop_reason": "end_turn", "usage": {"input_tokens": 5, "output_tokens": 3}
    }));
    let (vllm_url, upstream, _v) = spawn_mock_vllm_messages(bodies).await;
    let (search_url, mut captured, _s) = spawn_mock_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
    let mut request = serde_json::json!({
        "model": "qwen3", "max_tokens": 1024, "stream": false,
        "messages": [{"role": "user", "content": "Search."}],
        "tools": [{"type": "web_search_20250305", "name": "web_search"}]
    });
    if let Some(max_uses) = max_uses {
        request["tools"][0]["max_uses"] = max_uses.into();
    }
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let registry = build_tool_registry(&tools, &exec_ctx).await;

    let message = run_test_messages_loop(request, &registry, &exec_ctx)
        .await
        .expect("loop runs");
    let content = message["content"].as_array().expect("content");
    assert_eq!(content.last().expect("final answer")["text"], "Done.");

    let mut searched = Vec::new();
    while let Ok(search) = captured.try_recv() {
        searched.push(search.body["query"].as_str().expect("query").to_owned());
    }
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

/// `max_uses` limits the searches performed, so a batched call is charged for
/// every query. A call the remaining budget cannot cover is refused whole and
/// leaves the budget for a later call that fits, in this round or the next.
#[tokio::test]
async fn native_web_search_max_uses_counts_every_batched_query() {
    let (searched, outcomes) = native_search_outcomes(
        Some(2),
        &[
            vec![
                search_call("t1", serde_json::json!({"queries": ["a one", "a two", "a three"]})),
                search_call("t2", serde_json::json!({"query": "b one"})),
                search_call("t3", serde_json::json!({"queries": ["c one", "c two"]})),
            ],
            vec![search_call("t4", serde_json::json!({"query": "d one"}))],
            vec![search_call("t5", serde_json::json!({"query": "e one"}))],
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

/// A call with malformed arguments performs no search, so it must not use up
/// the budget of one that can run.
#[tokio::test]
async fn native_web_search_malformed_calls_do_not_use_the_budget() {
    let (searched, outcomes) = native_search_outcomes(
        Some(1),
        &[vec![
            search_call("t1", serde_json::json!({"queries": []})),
            search_call("t2", serde_json::json!("not an object")),
            search_call("t3", serde_json::json!({"query": "kept"})),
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
async fn native_web_search_budget_admits_what_fits() {
    let (searched, outcomes) = native_search_outcomes(
        Some(3),
        &[vec![search_call("t1", serde_json::json!({"queries": ["a", "b", "c"]}))]],
    )
    .await;
    assert_eq!(searched, ["a", "b", "c"]);
    assert_eq!(outcomes, [vec![None]]);

    let (searched, outcomes) = native_search_outcomes(
        None,
        &[vec![
            search_call("t1", serde_json::json!({"queries": ["a", "b", "c", "d", "e"]})),
            search_call("t2", serde_json::json!({"query": "f"})),
        ]],
    )
    .await;
    assert_eq!(searched, ["a", "b", "c", "d", "e", "f"]);
    assert_eq!(outcomes, [vec![None, None]]);
}

// ── Repro tests for Maral's #131 review (currently FAILING — proves each bug) ──

// F3: the assistant turn fed back on the next round must preserve preceding
// thinking/text/signature blocks, not just the gateway tool_use. Dropping them
// loses conversation state and breaks extended-thinking round-tripping.
#[tokio::test]
async fn repro_f3_next_round_preserves_thinking_and_text_blocks() {
    // Round 0: assistant emits thinking + text + a gateway tool_use.
    let round0 = serde_json::json!({
        "id": "m", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [
            {"type": "thinking", "thinking": "let me search", "signature": "sig_abc"},
            {"type": "text", "text": "I'll look that up."},
            {"type": "tool_use", "id": "t1", "name": "web_search", "input": {"query": "rust"}}
        ],
        "stop_reason": "tool_use", "usage": {"input_tokens": 5, "output_tokens": 3}
    });
    let round1 = serde_json::json!({
        "id": "m2", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "text", "text": "Rust 1.89.0."}],
        "stop_reason": "end_turn", "usage": {"input_tokens": 5, "output_tokens": 3}
    });
    let (vllm_url, upstream, _v) = spawn_mock_vllm_messages(vec![round0, round1]).await;
    let (search_url, _rx, _s) = spawn_mock_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
    let request = web_search_request();
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let registry = build_tool_registry(&tools, &exec_ctx).await;
    run_test_messages_loop(request, &registry, &exec_ctx).await.unwrap();

    // Inspect the assistant turn the loop appended for round 2.
    let reqs = upstream.requests.lock().await;
    let round2_msgs = reqs[1]["messages"].as_array().expect("round-2 messages");
    let assistant = round2_msgs
        .iter()
        .rev()
        .find(|m| m["role"] == "assistant")
        .expect("round-2 has a reconstructed assistant turn");
    let block_types: Vec<&str> = assistant["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["type"].as_str())
        .collect();
    // The model's thinking + text must be carried forward alongside the tool_use.
    assert!(
        block_types.contains(&"thinking"),
        "thinking preserved in history: {block_types:?}"
    );
    assert!(
        block_types.contains(&"text"),
        "text preserved in history: {block_types:?}"
    );
    assert!(block_types.contains(&"tool_use"), "tool_use present: {block_types:?}");
}

// F5: mixed gateway + client tool_use — the non-streaming path must NOT expose
// the gateway tool_use (hide-the-call), matching streaming. One consistent
// policy: surface the client tool_use, suppress the gateway one, stop the loop.
#[tokio::test]
async fn repro_f5_mixed_call_hides_gateway_tool_use() {
    let body = serde_json::json!({
        "id": "m", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [
            {"type": "tool_use", "id": "g1", "name": "web_search", "input": {"query": "x"}},
            {"type": "tool_use", "id": "c1", "name": "get_weather", "input": {"city": "SF"}}
        ],
        "stop_reason": "tool_use", "usage": {"input_tokens": 5, "output_tokens": 3}
    });
    let mut request = web_search_request();
    request["tools"] = serde_json::json!([
        {"name": "web_search", "description": "s", "input_schema": {"type": "object"}},
        {"name": "get_weather", "description": "w", "input_schema": {"type": "object"}}
    ]);
    let (result, _calls) = run_against(vec![body], request).await;
    let names: Vec<&str> = result["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["type"] == "tool_use")
        .filter_map(|b| b["name"].as_str())
        .collect();
    assert!(names.contains(&"get_weather"), "client tool_use surfaces: {names:?}");
    assert!(
        !names.contains(&"web_search"),
        "gateway tool_use must be hidden: {names:?}"
    );
}

/// Build a registry + `exec_ctx` for a canned single-turn upstream (no search
/// hit expected).
async fn run_against(bodies: Vec<Value>, request: Value) -> (Value, usize) {
    let (vllm_url, upstream, _v) = spawn_mock_vllm_messages(bodies).await;
    let (search_url, _rx, _s) = spawn_mock_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap_or_default();
    let registry = build_tool_registry(&tools, &exec_ctx).await;
    let result = run_test_messages_loop(request, &registry, &exec_ctx).await.unwrap();
    (result, upstream.calls.load(Ordering::SeqCst))
}

// E2: gateway tool declared but the model answers directly (end_turn) — one
// round, returned as-is, no loop.
#[tokio::test]
async fn messages_loop_returns_immediately_when_model_does_not_call_tool() {
    let body = serde_json::json!({
        "id": "m", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "text", "text": "Rust 1.89.0."}],
        "stop_reason": "end_turn", "usage": {"input_tokens": 5, "output_tokens": 3}
    });
    let (result, calls) = run_against(vec![body], web_search_request()).await;
    assert_eq!(calls, 1, "one round only");
    assert_eq!(result["stop_reason"], "end_turn");
    assert_eq!(result["content"][0]["text"], "Rust 1.89.0.");
    assert_eq!(
        result["usage"],
        serde_json::json!({"input_tokens": 5, "output_tokens": 3}),
        "a single round's usage is returned unchanged"
    );
}

// E7: a client-owned tool_use in the turn must be returned to the client (the
// loop can't execute it server-side), even if a gateway tool is also declared.
#[tokio::test]
async fn messages_loop_returns_client_owned_tool_use_to_client() {
    let body = serde_json::json!({
        "id": "m", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "tool_use", "id": "t1", "name": "get_weather", "input": {"city": "SF"}}],
        "stop_reason": "tool_use", "usage": {"input_tokens": 5, "output_tokens": 3}
    });
    // Declare BOTH a gateway tool and the client tool.
    let mut request = web_search_request();
    request["tools"] = serde_json::json!([
        {"name": "web_search", "description": "s", "input_schema": {"type": "object"}},
        {"name": "get_weather", "description": "w", "input_schema": {"type": "object"}}
    ]);
    let (result, calls) = run_against(vec![body], request).await;
    assert_eq!(calls, 1, "client tool_use ends the loop in one round");
    assert_eq!(result["stop_reason"], "tool_use");
    assert_eq!(
        result["content"][0]["name"], "get_weather",
        "client tool_use surfaces to the client"
    );
}

fn gateway_round_body(usage: &Value) -> Value {
    serde_json::json!({
        "id": "m1", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "tool_use", "id": "t1", "name": "web_search", "input": {"query": "rust"}}],
        "stop_reason": "tool_use", "usage": usage
    })
}

// Part of #315: the hidden gateway round's usage is folded into the returned
// message whether the turn ends in text or hands a client tool_use back. Cache
// counters reported by one round survive, and non-counter fields pass through
// from the final round.
#[tokio::test]
async fn messages_loop_reports_usage_of_every_gateway_round() {
    let first = gateway_round_body(&serde_json::json!({
        "input_tokens": 10, "output_tokens": 4, "cache_read_input_tokens": 128, "service_tier": "standard"
    }));
    let text = serde_json::json!({
        "id": "m2", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "text", "text": "Rust 1.89.0."}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 20, "output_tokens": 6, "server_tool_use": {"web_search_requests": 0}}
    });
    let (result, calls) = run_against(vec![first.clone(), text], web_search_request()).await;
    assert_eq!(calls, 2, "tool round + final round");
    assert_eq!(
        result["usage"],
        serde_json::json!({
            "input_tokens": 30, "output_tokens": 10, "cache_read_input_tokens": 128,
            "server_tool_use": {"web_search_requests": 0}
        })
    );

    let client_call = serde_json::json!({
        "id": "m2", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "tool_use", "id": "t2", "name": "get_weather", "input": {"city": "SF"}}],
        "stop_reason": "tool_use", "usage": {"input_tokens": 20, "output_tokens": 6}
    });
    let mut request = web_search_request();
    request["tools"] = serde_json::json!([
        {"name": "web_search", "description": "s", "input_schema": {"type": "object"}},
        {"name": "get_weather", "description": "w", "input_schema": {"type": "object"}}
    ]);
    let (result, calls) = run_against(vec![first, client_call], request).await;
    assert_eq!(calls, 2, "tool round + client tool_use round");
    assert_eq!(result["stop_reason"], "tool_use");
    assert_eq!(result["content"][0]["name"], "get_weather");
    assert_eq!(
        result["usage"],
        serde_json::json!({"input_tokens": 30, "output_tokens": 10, "cache_read_input_tokens": 128})
    );
}

// A final round that omits `usage` must not erase the hidden round's cost;
// a single round without `usage` stays exactly as the upstream sent it.
#[tokio::test]
async fn messages_loop_reports_hidden_round_usage_when_the_final_round_omits_it() {
    let first = gateway_round_body(&serde_json::json!({"input_tokens": 10, "output_tokens": 4}));
    let text = serde_json::json!({
        "id": "m2", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "text", "text": "Rust 1.89.0."}], "stop_reason": "end_turn"
    });
    let (result, calls) = run_against(vec![first, text.clone()], web_search_request()).await;
    assert_eq!(calls, 2, "tool round + final round");
    assert_eq!(
        result["usage"],
        serde_json::json!({"input_tokens": 10, "output_tokens": 4})
    );

    let (result, calls) = run_against(vec![text], web_search_request()).await;
    assert_eq!(calls, 1, "one round only");
    assert!(
        result.get("usage").is_none(),
        "no usage is invented for a single round: {result}"
    );
}

fn native_web_search_request() -> Value {
    serde_json::json!({
        "model": "qwen3", "max_tokens": 1024, "stream": false,
        "messages": [{"role": "user", "content": "What is the latest stable Rust release?"}],
        "tools": [{"type": "web_search_20250305", "name": "web_search"}]
    })
}

// A round that ends while a gateway call is present must not expose that call.
// The client declared `web_search` as a server tool, so a surfaced `tool_use`
// names a tool it never agreed to run. Truncation is the realistic trigger: the
// model began a search and hit the token limit, so the call is not executed.
#[tokio::test]
async fn messages_loop_hides_a_gateway_call_on_a_terminal_round() {
    for stop in [
        "max_tokens",
        "stop_sequence",
        "pause_turn",
        "refusal",
        "surprise_future_stop",
    ] {
        let truncated = serde_json::json!({
            "id": "m1", "type": "message", "role": "assistant", "model": "qwen3",
            "content": [
                {"type": "text", "text": "Let me look that up."},
                {"type": "tool_use", "id": "t1", "name": "web_search", "input": {"query": "rust"}}
            ],
            "stop_reason": stop, "usage": {"input_tokens": 10, "output_tokens": 4}
        });
        let (result, calls) = run_against(vec![truncated], native_web_search_request()).await;
        assert_eq!(calls, 1, "{stop}: the round is terminal, so the loop runs once");
        let content = result["content"].as_array().unwrap();
        assert!(
            !content.iter().any(|block| block["type"] == "tool_use"),
            "{stop}: gateway tool_use surfaced to the client: {content:?}"
        );
        assert_eq!(content.len(), 1, "{stop}: the visible blocks survive: {content:?}");
        assert_eq!(content[0]["text"], "Let me look that up.");
        assert_eq!(result["stop_reason"], stop, "{stop}: the terminal reason is unchanged");
        assert_eq!(
            result["usage"],
            serde_json::json!({"input_tokens": 10, "output_tokens": 4}),
            "{stop}: a single round's usage is unchanged"
        );
    }
}

// vLLM labels a completed, explicitly named call `end_turn`, and the loop
// accepts that stop only when `tool_choice` selected the gateway tool. Any other
// `end_turn` that still carries a gateway call — here `tool_choice` is unset —
// is terminal, so the call is not executed and must stay hidden.
#[tokio::test]
async fn messages_loop_hides_an_unexecuted_gateway_call_labelled_end_turn() {
    let body = serde_json::json!({
        "id": "m1", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "tool_use", "id": "t1", "name": "web_search", "input": {"query": "rust"}}],
        "stop_reason": "end_turn", "usage": {"input_tokens": 10, "output_tokens": 4}
    });
    let (result, calls) = run_against(vec![body], native_web_search_request()).await;
    assert_eq!(
        calls, 1,
        "the loop does not execute a call it does not accept as a tool stop"
    );
    let content = result["content"].as_array().unwrap();
    assert!(
        !content.iter().any(|block| block["type"] == "tool_use"),
        "gateway tool_use surfaced to the client: {content:?}"
    );
    assert!(content.is_empty(), "the hidden call was the only block: {content:?}");
    assert_eq!(result["stop_reason"], "end_turn", "the terminal reason is unchanged");
}

// Multi-round (3 rounds): replay the live-recorded sequential cassette
// (tool_use -> tool_use -> text). The loop must run three upstream rounds,
// hit the search backend twice, and surface only the final text.
#[tokio::test]
async fn messages_loop_multi_round_sequential() {
    let bodies = cassette_bodies_at(&format!(
        "{MULTIROUND_DIR}/sequential-web-search-qwen3-nonstreaming.yaml"
    ));
    assert_eq!(bodies.len(), 3, "cassette has 3 upstream rounds");
    let (vllm_url, upstream, _v) = spawn_mock_vllm_messages(bodies).await;
    let (search_url, mut captured, _s) = spawn_mock_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
    let request = web_search_request();
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let registry = build_tool_registry(&tools, &exec_ctx).await;

    let result = run_test_messages_loop(request, &registry, &exec_ctx).await.unwrap();

    assert_eq!(upstream.calls.load(Ordering::SeqCst), 3, "three upstream rounds");
    // Two gateway searches executed (rounds 0 and 1).
    recv_search(&mut captured, "first search").await;
    recv_search(&mut captured, "second search").await;
    let content = result["content"].as_array().unwrap();
    assert!(!content.iter().any(|b| b["type"] == "tool_use"), "gateway tools hidden");
    assert_eq!(result["stop_reason"], "end_turn");
    // Part of #315: the recording's rounds cost 196+6479+10291 input and
    // 352+880+427 output tokens; the client sees the whole turn, not round 3.
    assert_eq!(
        result["usage"],
        serde_json::json!({"input_tokens": 16966, "output_tokens": 1659}),
        "usage sums every round"
    );
}

// Parallel: replay the live-recorded parallel cassette (two tool_use blocks in
// one turn). Both gateway calls execute; neither surfaces.
#[tokio::test]
async fn messages_loop_parallel_tool_use() {
    let bodies = cassette_bodies_at(&format!("{MULTIROUND_DIR}/parallel-web-search-qwen3-nonstreaming.yaml"));
    let (vllm_url, upstream, _v) = spawn_mock_vllm_messages(bodies).await;
    let (search_url, mut captured, _s) = spawn_mock_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
    let request = web_search_request();
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let registry = build_tool_registry(&tools, &exec_ctx).await;

    let result = run_test_messages_loop(request, &registry, &exec_ctx).await.unwrap();

    // Two parallel gateway calls both executed against the backend.
    recv_search(&mut captured, "first parallel search").await;
    recv_search(&mut captured, "second parallel search").await;
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2, "tool round + final round");
    let content = result["content"].as_array().unwrap();
    assert!(!content.iter().any(|b| b["type"] == "tool_use"), "gateway tools hidden");
    // Round 2 fed BOTH tool_results back.
    let reqs = upstream.requests.lock().await;
    let round2 = reqs[1]["messages"].as_array().unwrap();
    let tool_results: usize = round2
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .filter(|b| b["type"] == "tool_result")
        .count();
    assert_eq!(tool_results, 2, "both parallel tool_results fed back");
    // Part of #315: 172+10609 input and 459+331 output tokens across both rounds.
    assert_eq!(
        result["usage"],
        serde_json::json!({"input_tokens": 10781, "output_tokens": 790}),
        "usage sums the tool round and the final round"
    );
}

// E5: a gateway tool that fails to dispatch (search backend returns 500) becomes
// an error tool_result fed back to the model — never a whole-request failure.
#[tokio::test]
async fn messages_loop_tool_failure_becomes_error_tool_result() {
    // Round 0: web_search call; round 1: final text (model recovers from the error).
    let round0 = serde_json::json!({
        "id": "m", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "tool_use", "id": "t1", "name": "web_search", "input": {"query": "x"}}],
        "stop_reason": "tool_use", "usage": {"input_tokens": 5, "output_tokens": 3}
    });
    let round1 = serde_json::json!({
        "id": "m2", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "text", "text": "Search failed, here's what I know."}],
        "stop_reason": "end_turn", "usage": {"input_tokens": 5, "output_tokens": 3}
    });
    let (vllm_url, upstream, _v) = spawn_mock_vllm_messages(vec![round0, round1]).await;
    // Search backend that returns 500 → dispatch error.
    let (search_url, mut captured, _s) = spawn_failing_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
    let request = web_search_request();
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let registry = build_tool_registry(&tools, &exec_ctx).await;

    let result = run_test_messages_loop(request, &registry, &exec_ctx).await.unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(5), captured.recv())
        .await
        .expect("failing search backend should be reached within 5 seconds")
        .expect("failing search backend should receive a request");

    // The request did NOT fail — it looped to a final answer.
    assert_eq!(result["stop_reason"], "end_turn");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
    // Round 2 fed back a tool_result (carrying the error text), not a hard failure.
    let reqs = upstream.requests.lock().await;
    let round2 = reqs[1]["messages"].as_array().unwrap();
    let has_tool_result = round2
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .any(|b| b["type"] == "tool_result");
    assert!(has_tool_result, "tool failure fed back as an (error) tool_result");
}

// E14: an upstream error body mid-loop is surfaced (not swallowed or looped on).
#[tokio::test]
async fn messages_loop_surfaces_upstream_error_body() {
    let err = serde_json::json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}});
    let (result, calls) = run_against(vec![err], web_search_request()).await;
    assert_eq!(calls, 1, "error surfaced on the first round, no loop");
    assert_eq!(result["type"], "error");
    assert_eq!(result["error"]["type"], "overloaded_error");
}

// #315: an upstream error after a hidden gateway round reports the usage already
// observed as partial, instead of dropping it with the error envelope.
#[tokio::test]
async fn messages_loop_reports_partial_usage_on_upstream_error() {
    let tool_round = serde_json::json!({
        "id": "m1", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "tool_use", "id": "t1", "name": "web_search", "input": {"query": "rust"}}],
        "stop_reason": "tool_use", "usage": {"input_tokens": 10, "output_tokens": 4}
    });
    let err = serde_json::json!({
        "type": "error", "error": {"type": "overloaded_error", "message": "busy"},
        "usage": {"input_tokens": 3, "output_tokens": 1}
    });
    let (result, calls) = run_against(vec![tool_round, err], web_search_request()).await;
    assert_eq!(calls, 2, "the error round is surfaced after the tool round");
    assert_eq!(result["type"], "error");
    assert_eq!(result["error"]["type"], "overloaded_error");
    assert_eq!(
        result["usage"],
        serde_json::json!({"input_tokens": 13, "output_tokens": 5}),
        "the committed tool round plus the failing round's own usage are reported as partial"
    );
}

// E4: the loop caps at MAX rounds. Feed an unbounded run of tool_use rounds and
// assert it terminates with an error rather than looping forever.
#[tokio::test]
async fn messages_loop_caps_at_max_rounds() {
    let tool_round = serde_json::json!({
        "id": "m", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "tool_use", "id": "t", "name": "web_search", "input": {"query": "x"}}],
        "stop_reason": "tool_use", "usage": {"input_tokens": 1, "output_tokens": 1}
    });
    // 20 tool rounds available, but the loop must stop at its cap (10).
    let bodies = vec![tool_round; 20];
    let (vllm_url, upstream, _v) = spawn_mock_vllm_messages(bodies).await;
    let (search_url, _rx, _s) = spawn_mock_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
    let request = web_search_request();
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let registry = build_tool_registry(&tools, &exec_ctx).await;

    let result = run_test_messages_loop(request, &registry, &exec_ctx).await.unwrap();

    let calls = upstream.calls.load(Ordering::SeqCst);
    assert!(calls <= 10, "loop must cap at MAX_GATEWAY_TOOL_ROUNDS (got {calls})");
    assert_eq!(result["type"], "error", "round-budget exhaustion surfaces an error");
    assert!(
        result["error"]["message"].as_str().unwrap().contains("rounds"),
        "error mentions the round cap"
    );
    // #315: the cost of the committed tool rounds is reported as partial
    // (10 rounds x 1/1), not dropped with the error envelope.
    assert_eq!(
        result["usage"],
        serde_json::json!({"input_tokens": 10, "output_tokens": 10}),
        "round-budget exhaustion reports the usage observed so far"
    );
}

// E3: a malformed tool_use.input (not an object) must not panic — the arg
// stringification falls back and the call still dispatches.
#[tokio::test]
async fn messages_loop_handles_malformed_tool_input() {
    let round0 = serde_json::json!({
        "id": "m", "type": "message", "role": "assistant", "model": "qwen3",
        // input as a bare string instead of an object.
        "content": [{"type": "tool_use", "id": "t1", "name": "web_search", "input": "not-an-object"}],
        "stop_reason": "tool_use", "usage": {"input_tokens": 1, "output_tokens": 1}
    });
    let round1 = serde_json::json!({
        "id": "m2", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "text", "text": "done"}],
        "stop_reason": "end_turn", "usage": {"input_tokens": 1, "output_tokens": 1}
    });
    let (result, calls) = run_against(vec![round0, round1], web_search_request()).await;
    assert_eq!(calls, 2, "loop still ran the tool round + final");
    assert_eq!(result["stop_reason"], "end_turn");
}

// #116 (Stage 3 parity): a multi-block `system` (attribution block + instructions,
// the shape Claude Code sends) must survive the gateway tool loop unchanged. The
// loop only appends the assistant turn + tool_result to `messages`
// (`append_round_to_history`) and must never touch `system` — so round 2's
// upstream body must carry the identical `system` blocks it started with.
#[tokio::test]
async fn messages_loop_preserves_multi_block_system_across_rounds() {
    let round0 = serde_json::json!({
        "id": "m", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "tool_use", "id": "t1", "name": "web_search", "input": {"query": "x"}}],
        "stop_reason": "tool_use", "usage": {"input_tokens": 5, "output_tokens": 3}
    });
    let round1 = serde_json::json!({
        "id": "m2", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "text", "text": "Rust 1.89.0."}],
        "stop_reason": "end_turn", "usage": {"input_tokens": 5, "output_tokens": 3}
    });
    let (vllm_url, upstream, _v) = spawn_mock_vllm_messages(vec![round0, round1]).await;
    let (search_url, _rx, _s) = spawn_mock_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;

    let system = serde_json::json!([
        {"type": "text", "text": "<attribution>session-1</attribution>"},
        {"type": "text", "text": "You are helpful."}
    ]);
    let mut request = web_search_request();
    request["system"] = system.clone();
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let registry = build_tool_registry(&tools, &exec_ctx).await;

    let result = run_test_messages_loop(request, &registry, &exec_ctx).await.unwrap();
    assert_eq!(result["stop_reason"], "end_turn");
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2, "tool round + final round");

    // Both upstream rounds must carry the identical multi-block `system`.
    let reqs = upstream.requests.lock().await;
    assert_eq!(reqs[0]["system"], system, "round 1 forwards the system blocks verbatim");
    assert_eq!(
        reqs[1]["system"], system,
        "round 2 (after append_round_to_history) still carries the system blocks unchanged"
    );
}

#[tokio::test]
async fn messages_loop_preserves_sampling_and_extension_fields_across_rounds() {
    let round0 = serde_json::json!({
        "id": "m", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "tool_use", "id": "t1", "name": "web_search", "input": {"query": "x"}}],
        "stop_reason": "tool_use", "usage": {"input_tokens": 5, "output_tokens": 3}
    });
    let round1 = serde_json::json!({
        "id": "m2", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "text", "text": "done"}],
        "stop_reason": "end_turn", "usage": {"input_tokens": 5, "output_tokens": 3}
    });
    let (vllm_url, upstream, _v) = spawn_mock_vllm_messages(vec![round0, round1]).await;
    let (search_url, _rx, _s) = spawn_mock_search().await;
    let exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;

    let mut request = web_search_request();
    request["temperature"] = serde_json::json!(0.3);
    request["top_p"] = serde_json::json!(0.9);
    request["top_k"] = serde_json::json!(40);
    request["metadata"] = serde_json::json!({"user_id": "u-1"});
    request["stop_sequences"] = serde_json::json!(["\n\nHuman:"]);
    request["container"] = serde_json::json!({"id": "cntr_1"});
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let registry = build_tool_registry(&tools, &exec_ctx).await;

    let result = run_test_messages_loop(request.clone(), &registry, &exec_ctx)
        .await
        .unwrap();
    assert_eq!(result["stop_reason"], "end_turn");
    let reqs = upstream.requests.lock().await;
    assert_eq!(reqs.len(), 2, "tool round + final round");
    for field in [
        "temperature",
        "top_p",
        "top_k",
        "metadata",
        "stop_sequences",
        "container",
    ] {
        assert_eq!(reqs[0][field], request[field], "round 1 drops {field}");
        assert_eq!(reqs[1][field], request[field], "round 2 drops {field}");
    }
}

#[tokio::test]
async fn messages_loop_preserves_claude_code_cache_control_across_rounds() {
    let round0 = serde_json::json!({
        "id": "m", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "tool_use", "id": "t1", "name": "WebSearch", "input": {"query": "rust"}}],
        "stop_reason": "tool_use", "usage": {"input_tokens": 5, "output_tokens": 3}
    });
    let round1 = serde_json::json!({
        "id": "m2", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "text", "text": "Rust is stable."}],
        "stop_reason": "end_turn", "usage": {"input_tokens": 5, "output_tokens": 3}
    });
    let (vllm_url, upstream, _v) = spawn_mock_vllm_messages(vec![round0, round1]).await;
    let (search_url, mut search_requests, _s) = spawn_mock_search().await;
    let mut exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
    exec_ctx.messages.gateway_tools = GatewayToolMap::from_pairs([("WebSearch", "web_search")]);

    let request: Value = serde_json::from_str(CLAUDE_CODE_CACHE_CONTROL_REQUEST).unwrap();
    let original_system = request["system"].clone();
    let original_user_message = request["messages"][0].clone();
    let original_tools = request["tools"].clone();
    let tools: Vec<ToolParam> = serde_json::from_value(original_tools.clone()).unwrap();
    let registry = build_tool_registry(&tools, &exec_ctx).await;

    let result = run_test_messages_loop(request, &registry, &exec_ctx).await.unwrap();
    assert_eq!(result["stop_reason"], "end_turn");
    let search_request = search_requests
        .try_recv()
        .expect("WebSearch alias dispatches to the gateway search backend");
    assert_eq!(search_request.body["query"], "rust");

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

/// The dual-view context exists so the upstream body stays the client's own
/// JSON. A typed round-trip through `MessagesRequest` would not: `ContentBlock`
/// models only the fields the gateway reads and catches everything else in
/// `#[serde(other)] Unknown`, which re-serializes as a literal
/// `{"type":"unknown"}` block. This locks in that the raw body — not the typed
/// view — is what reaches vLLM, across a gateway round.
#[tokio::test]
async fn messages_loop_preserves_unmodeled_blocks_and_tool_result_fields_across_rounds() {
    let round0 = serde_json::json!({
        "id": "m", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "tool_use", "id": "t2", "name": "WebSearch", "input": {"query": "rust"}}],
        "stop_reason": "tool_use", "usage": {"input_tokens": 5, "output_tokens": 3}
    });
    let round1 = serde_json::json!({
        "id": "m2", "type": "message", "role": "assistant", "model": "qwen3",
        "content": [{"type": "text", "text": "Done."}],
        "stop_reason": "end_turn", "usage": {"input_tokens": 5, "output_tokens": 3}
    });
    let (vllm_url, upstream, _v) = spawn_mock_vllm_messages(vec![round0, round1]).await;
    let (search_url, _search_requests, _s) = spawn_mock_search().await;
    let mut exec_ctx = build_exec_ctx(&vllm_url, &search_url).await;
    exec_ctx.messages.gateway_tools = GatewayToolMap::from_pairs([("WebSearch", "web_search")]);

    // Every block here is either unmodeled by `ContentBlock` (`image`,
    // `redacted_thinking`) or carries fields it does not model (`citations`,
    // `is_error`, `cache_control`, a non-text `tool_result` part).
    let request = serde_json::json!({
        "model": "qwen3", "max_tokens": 1024, "stream": false,
        "messages": [
            {"role": "user", "content": [
                {"type": "text", "text": "What is this?",
                 "citations": [{"type": "web_search_result_location", "url": "https://example.com"}]},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
            ]},
            {"role": "assistant", "content": [
                {"type": "redacted_thinking", "data": "encrypted-blob"},
                {"type": "tool_use", "id": "t1", "name": "WebSearch", "input": {"query": "prior"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "is_error": true,
                 "cache_control": {"type": "ephemeral", "ttl": "5m"},
                 "content": [
                     {"type": "text", "text": "search failed"},
                     {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "BBBB"}}
                 ]}
            ]}
        ],
        "tools": [{"name": "WebSearch", "description": "Search the web",
            "input_schema": {"type": "object", "properties": {"query": {"type": "string"}}}}]
    });
    let original_messages = request["messages"].clone();
    let tools: Vec<ToolParam> = serde_json::from_value(request["tools"].clone()).unwrap();
    let registry = build_tool_registry(&tools, &exec_ctx).await;

    let result = run_test_messages_loop(request, &registry, &exec_ctx).await.unwrap();
    assert_eq!(result["stop_reason"], "end_turn");

    let requests = upstream.requests.lock().await;
    assert_eq!(requests.len(), 2, "tool round + final round");
    for upstream_request in requests.iter() {
        let messages = upstream_request["messages"].as_array().expect("messages");
        assert_eq!(
            &messages[..3],
            original_messages.as_array().unwrap().as_slice(),
            "the client's own blocks reach upstream untouched"
        );
        // The failure mode a typed round-trip would introduce.
        let rendered = serde_json::to_string(upstream_request).unwrap();
        assert!(
            !rendered.contains(r#""type":"unknown""#),
            "no block collapsed to Unknown"
        );
    }
    // Round 2 carries the appended gateway turn on top of the untouched prefix.
    let round_two = requests[1]["messages"].as_array().expect("messages");
    assert_eq!(round_two.len(), 5, "3 client turns + assistant turn + tool_result turn");
    assert_eq!(round_two[3]["content"][0]["id"], "t2");
    assert_eq!(round_two[4]["content"][0]["type"], "tool_result");
}
