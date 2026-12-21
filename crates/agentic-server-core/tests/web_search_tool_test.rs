use agentic_core::test_support::TestContext;
use agentic_core::types::ServiceTier;
use agentic_core::types::model_capabilities::{ModelCapabilities, ModelOverride};
use agentic_core::types::request_response::ServingHintsBackend;
use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use agentic_core::executor::{ConversationHandler, ExecuteRequest, ExecutionContext, ResponseHandler};
use agentic_core::storage::{ConversationStore, ResponseStore};
use agentic_core::tool::{GatewayExecutor, ToolOutput, WebSearchHandler, model_visible_namespace_member_name};
use agentic_core::types::event::MessageStatus;
use agentic_core::types::io::output::{FunctionToolCall, GatewayCallStatus};
use agentic_core::types::io::{
    FunctionToolResultMessage, InputItem, ItemOrder, ItemPage, OutputItem, ResponsesInput, ToolCallOutput, ToolChoice,
};
use agentic_core::types::request_response::{RequestPayload, ResponsePayload, ResponseTextConfig};
use agentic_core::types::tools::{ResponsesTool, WebSearchToolParam};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::routing::{get, post};
use axum::{Json, Router};
use either::Either;
use futures::StreamExt;
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};

mod support;

const WEB_SEARCH_CASSETTE_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/cassettes/web_search");
const WEB_SEARCH_GATEWAY_MODEL: &str = "Qwen/Qwen3.5-35B-A3B-FP8";
const WEB_SEARCH_GATEWAY_MODEL_SLUG: &str = "Qwen-Qwen3.5-35B-A3B-FP8";
const WEB_SEARCH_OPENAI_MODEL: &str = "gpt-5.6";
const WEB_SEARCH_OPENAI_MODEL_SLUG: &str = "gpt-5.6";

fn load_recorded_web_search_pair(streaming: bool) -> (support::Cassette, support::Cassette) {
    let mode = if streaming { "streaming" } else { "nonstreaming" };
    let openai = support::load_cassette(&format!(
        "{WEB_SEARCH_CASSETTE_DIR}/web-search-openai-reference-{WEB_SEARCH_OPENAI_MODEL_SLUG}-{mode}.yaml"
    ));
    let gateway = support::load_cassette(&format!(
        "{WEB_SEARCH_CASSETTE_DIR}/web-search-gateway-{WEB_SEARCH_GATEWAY_MODEL_SLUG}-{mode}.yaml"
    ));
    (openai, gateway)
}

fn recorded_sse_events(turn: &support::Turn) -> Vec<serde_json::Value> {
    support::recorded_named_sse_events(turn)
}

fn streamed_sse_events(chunks: &[String]) -> Vec<serde_json::Value> {
    support::streamed_sse_events(chunks)
}

fn recorded_terminal_output(turn: &support::Turn) -> Vec<serde_json::Value> {
    if let Some(body) = &turn.response.body {
        assert_eq!(body["status"], "completed");
        return body["output"]
            .as_array()
            .expect("blocking response should contain output")
            .clone();
    }

    let events = recorded_sse_events(turn);
    let response = events
        .iter()
        .find(|event| event["type"] == "response.completed")
        .and_then(|event| event.get("response"))
        .expect("streaming response should contain response.completed");
    assert_eq!(response["status"], "completed");
    response["output"]
        .as_array()
        .expect("completed response should contain output")
        .clone()
}

fn assert_recorded_web_search_requests(openai: &support::Cassette, gateway: &support::Cassette, streaming: bool) {
    assert_eq!(openai.turns.len(), 1);
    assert_eq!(gateway.turns.len(), 1);
    let openai = &openai.turns[0].request;
    let gateway = &gateway.turns[0].request;

    assert_eq!(openai.path, "/v1/responses");
    assert_eq!(gateway.path, openai.path);
    assert_eq!(openai.body.model.as_deref(), Some(WEB_SEARCH_OPENAI_MODEL));
    assert_eq!(gateway.body.model.as_deref(), Some(WEB_SEARCH_GATEWAY_MODEL));
    assert_eq!(gateway.body.input, openai.body.input);
    assert_eq!(gateway.body.store, openai.body.store);
    assert_eq!(gateway.body.stream, streaming);
    assert_eq!(gateway.body.stream, openai.body.stream);
    assert_eq!(gateway.body.tools, openai.body.tools);
    assert_eq!(
        gateway.body.tools,
        vec![serde_json::json!({"type": "web_search_preview"})]
    );
    assert_eq!(gateway.body.tool_choice, openai.body.tool_choice);
    assert_eq!(gateway.body.tool_choice, Some(serde_json::json!("auto")));
    assert_eq!(gateway.body.max_output_tokens, openai.body.max_output_tokens);
    assert_eq!(gateway.body.max_output_tokens, Some(1024));
}

fn assert_recorded_web_search_output(output: &[serde_json::Value]) -> &serde_json::Value {
    assert!(
        !output
            .iter()
            .any(|item| item["type"] == "function_call" && item["name"] == "web_search"),
        "internal web_search function calls must not appear in public output"
    );
    let public_types: Vec<&str> = output
        .iter()
        .filter_map(|item| item["type"].as_str())
        .filter(|item_type| *item_type != "reasoning")
        .collect();
    assert_eq!(public_types, ["web_search_call", "message"]);

    let call = output
        .iter()
        .find(|item| item["type"] == "web_search_call")
        .expect("output should contain web_search_call");
    assert!(call["id"].as_str().is_some_and(|id| id.starts_with("ws_")));
    assert_eq!(call["status"], "completed");
    assert_eq!(call["action"]["type"], "search");
    assert_eq!(call["action"]["query"], "potato");
    assert!(
        output
            .iter()
            .any(|item| item["type"] == "message" && item["status"] == "completed"),
        "output should contain a completed assistant message"
    );
    call
}

fn assert_matching_recorded_web_search_action(openai_call: &serde_json::Value, gateway_call: &serde_json::Value) {
    let openai_action = &openai_call["action"];
    let gateway_action = &gateway_call["action"];

    assert_eq!(gateway_action["type"], openai_action["type"]);
    assert_eq!(gateway_action["query"], openai_action["query"]);
    assert_eq!(openai_action["queries"], serde_json::json!(["potato"]));

    let gateway_sources = gateway_action["sources"]
        .as_array()
        .expect("gateway search action should contain resolved sources");
    assert!(!gateway_sources.is_empty());
    assert!(
        gateway_sources
            .iter()
            .all(|source| { source["url"].as_str().is_some_and(|url| url.starts_with("https://")) })
    );
}

fn assert_recorded_web_search_lifecycle(turn: &support::Turn) -> String {
    let events = recorded_sse_events(turn);
    let expected_types = [
        "response.output_item.added",
        "response.web_search_call.in_progress",
        "response.web_search_call.searching",
        "response.web_search_call.completed",
        "response.output_item.done",
    ];
    let lifecycle: Vec<&serde_json::Value> = events
        .iter()
        .filter(|event| {
            event["type"]
                .as_str()
                .is_some_and(|event_type| event_type.starts_with("response.web_search_call."))
                || event["item"]["type"] == "web_search_call"
        })
        .collect();
    assert_eq!(
        lifecycle
            .iter()
            .filter_map(|event| event["type"].as_str())
            .collect::<Vec<_>>(),
        expected_types
    );

    let item_ids: Vec<&str> = lifecycle
        .iter()
        .map(|event| {
            event["item_id"]
                .as_str()
                .or_else(|| event["item"]["id"].as_str())
                .expect("web-search lifecycle event should contain an item id")
        })
        .collect();
    assert!(item_ids[0].starts_with("ws_"));
    assert!(item_ids.iter().all(|item_id| *item_id == item_ids[0]));

    let output_indexes: Vec<u64> = lifecycle
        .iter()
        .map(|event| {
            event["output_index"]
                .as_u64()
                .expect("web-search lifecycle event should contain output_index")
        })
        .collect();
    assert!(
        output_indexes
            .iter()
            .all(|output_index| *output_index == output_indexes[0])
    );

    let sequence_numbers: Vec<u64> = events
        .iter()
        .map(|event| {
            event["sequence_number"]
                .as_u64()
                .expect("recorded event should contain sequence_number")
        })
        .collect();
    assert_eq!(
        sequence_numbers,
        (0..u64::try_from(events.len()).unwrap()).collect::<Vec<_>>()
    );

    item_ids[0].to_owned()
}

#[test]
fn recorded_web_search_nonstreaming_matches_openai_contract() {
    let (openai, gateway) = load_recorded_web_search_pair(false);
    assert_recorded_web_search_requests(&openai, &gateway, false);

    let openai_output = recorded_terminal_output(&openai.turns[0]);
    let gateway_output = recorded_terminal_output(&gateway.turns[0]);
    assert!(
        openai_output.iter().any(|item| item["type"] == "reasoning"),
        "reasoning-capable OpenAI reference should contain a reasoning item"
    );
    assert!(
        gateway_output.iter().any(|item| item["type"] == "reasoning"),
        "gateway recording should contain a reasoning item"
    );
    let openai_call = assert_recorded_web_search_output(&openai_output);
    let gateway_call = assert_recorded_web_search_output(&gateway_output);
    assert_eq!(gateway_call["status"], openai_call["status"]);
    assert_matching_recorded_web_search_action(openai_call, gateway_call);
}

#[test]
fn recorded_web_search_streaming_matches_openai_contract() {
    let (openai, gateway) = load_recorded_web_search_pair(true);
    assert_recorded_web_search_requests(&openai, &gateway, true);

    let openai_id = assert_recorded_web_search_lifecycle(&openai.turns[0]);
    let gateway_id = assert_recorded_web_search_lifecycle(&gateway.turns[0]);
    let openai_output = recorded_terminal_output(&openai.turns[0]);
    let gateway_output = recorded_terminal_output(&gateway.turns[0]);
    assert!(
        gateway_output.iter().any(|item| item["type"] == "reasoning"),
        "gateway stream should preserve its reasoning items"
    );
    let openai_call = assert_recorded_web_search_output(&openai_output);
    let gateway_call = assert_recorded_web_search_output(&gateway_output);
    assert_eq!(openai_call["id"], openai_id);
    assert_eq!(gateway_call["id"], gateway_id);
    assert_eq!(gateway_call["status"], openai_call["status"]);
    assert_matching_recorded_web_search_action(openai_call, gateway_call);
}

#[derive(Debug)]
struct CapturedSearchRequest {
    api_key: String,
    body: serde_json::Value,
}

async fn spawn_mock_you() -> (
    String,
    mpsc::Receiver<CapturedSearchRequest>,
    tokio::task::JoinHandle<()>,
) {
    spawn_mock_you_with_response(
        StatusCode::OK,
        serde_json::json!({
            "results": {
                "web": [{
                    "url": "https://example.com/rust",
                    "title": "Rust async guide",
                    "description": "A useful guide",
                    "snippets": ["Use async carefully."]
                }],
                "news": []
            },
            "metadata": {
                "query": "rust async",
                "search_uuid": "search_123",
                "latency": 0.12
            }
        }),
    )
    .await
}

async fn spawn_mock_you_with_response(
    status: StatusCode,
    response_body: serde_json::Value,
) -> (
    String,
    mpsc::Receiver<CapturedSearchRequest>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, rx) = mpsc::channel(16);
    let app = Router::new()
        .route(
            "/v1/search",
            get(
                move |State(tx): State<mpsc::Sender<CapturedSearchRequest>>, headers: HeaderMap, uri: Uri| async move {
                    let api_key = headers
                        .get("x-api-key")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    let body = support::query_params_as_json(&uri);
                    tx.send(CapturedSearchRequest { api_key, body }).await.unwrap();
                    (status, Json(response_body.clone()))
                },
            ),
        )
        .with_state(tx);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), rx, handle)
}

async fn spawn_mock_you_waiting_for_two_searches() -> (
    String,
    mpsc::Receiver<CapturedSearchRequest>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, rx) = mpsc::channel(16);
    let started = Arc::new(AtomicUsize::new(0));
    let notify = Arc::new(Notify::new());
    let app = Router::new()
        .route(
            "/v1/search",
            get(
                move |State((tx, started, notify)): State<(
                    mpsc::Sender<CapturedSearchRequest>,
                    Arc<AtomicUsize>,
                    Arc<Notify>,
                )>,
                      headers: HeaderMap,
                      uri: Uri| async move {
                    let api_key = headers
                        .get("x-api-key")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    let body = support::query_params_as_json(&uri);
                    tx.send(CapturedSearchRequest {
                        api_key,
                        body: body.clone(),
                    })
                    .await
                    .unwrap();
                    if started.fetch_add(1, Ordering::SeqCst) + 1 >= 2 {
                        notify.notify_waiters();
                    }
                    while started.load(Ordering::SeqCst) < 2 {
                        notify.notified().await;
                    }

                    let query = body["query"].as_str().unwrap_or("unknown");
                    let slug = query.replace(' ', "-");
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "results": {
                                "web": [{
                                    "url": format!("https://example.com/{slug}"),
                                    "title": format!("{query} guide")
                                }],
                                "news": []
                            },
                            "metadata": {"query": query}
                        })),
                    )
                },
            ),
        )
        .with_state((tx, started, notify));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), rx, handle)
}

#[tokio::test]
async fn web_search_handler_gets_query_params_from_you_and_formats_results() {
    let (base_url, mut captured, _handle) = spawn_mock_you().await;
    let handler =
        WebSearchHandler::with_api_key(Arc::new(reqwest::Client::new()), "secret-you-key".to_owned(), &base_url);

    let output = handler
        .execute(
            "call_search",
            "web_search",
            r#"{"query":"rust async","count":2,"exclude_domains":["example.com","example.org"]}"#,
            &WebSearchToolParam::default(),
        )
        .await
        .unwrap();

    let request = captured.recv().await.expect("mock You.com should receive request");
    assert_eq!(request.api_key, "secret-you-key");
    assert_eq!(request.body["query"], "rust async");
    assert_eq!(request.body["count"], 2);
    assert_eq!(
        request.body["exclude_domains"],
        serde_json::json!(["example.com", "example.org"])
    );

    assert_eq!(output.call_id, "call_search");
    let output_json: serde_json::Value = serde_json::from_str(&output.output).unwrap();
    assert_eq!(output_json["query"], "rust async");
    assert_eq!(output_json["results"]["web"][0]["url"], "https://example.com/rust");
    assert_eq!(output_json["metadata"][0]["search_uuid"], "search_123");
}

#[tokio::test]
async fn web_search_handler_requires_base_url() {
    let handler = WebSearchHandler::with_api_key(Arc::new(reqwest::Client::new()), "secret-you-key".to_owned(), "");

    let err = handler
        .execute(
            "call_search",
            "web_search",
            r#"{"query":"rust async"}"#,
            &WebSearchToolParam::default(),
        )
        .await
        .unwrap_err();

    assert_eq!(
        err.to_string(),
        "invalid tool config: YOU_API_BASE_URL must be set to use the web_search tool"
    );
}

/// Exact pre-refactor serialization of [`spawn_mock_you`]'s response for the
/// request below, captured before the typed normalization introduced for
/// #291. For a response that only carries modeled fields in wire order, the
/// typed path must reproduce the legacy pass-through output byte-for-byte.
const MOCK_YOU_TOOL_OUTPUT: &str = concat!(
    r#"{"query":"rust async","queries":["rust async"],"#,
    r#""results":{"web":[{"url":"https://example.com/rust","title":"Rust async guide","#,
    r#""description":"A useful guide","snippets":["Use async carefully."]}],"news":[]},"#,
    r#""metadata":[{"query":"rust async","search_uuid":"search_123","latency":0.12}]}"#
);

#[tokio::test]
async fn web_search_handler_output_is_byte_identical_for_mock_you_response() {
    let (base_url, _captured, _handle) = spawn_mock_you().await;
    let handler =
        WebSearchHandler::with_api_key(Arc::new(reqwest::Client::new()), "secret-you-key".to_owned(), &base_url);
    let params = WebSearchToolParam::default();
    let arguments = r#"{"query":"rust async","count":2,"exclude_domains":["example.com","example.org"]}"#;

    let output = handler
        .execute("call_search", "web_search", arguments, &params)
        .await
        .unwrap();

    assert_eq!(output.output, MOCK_YOU_TOOL_OUTPUT);

    let call = FunctionToolCall {
        async_execution: false,
        agent: None,
        id: "fc_search".to_owned(),
        call_id: "call_search".to_owned(),
        name: "web_search".to_owned(),
        namespace: None,
        arguments: arguments.to_owned(),
        status: MessageStatus::Completed,
    };
    let public = handler
        .public_output(&call, &output, GatewayCallStatus::Completed, &params)
        .expect("web_search_call public output");
    assert_eq!(
        serde_json::to_value(&public).unwrap(),
        serde_json::json!({
            "id": "ws_search",
            "type": "web_search_call",
            "status": "completed",
            "action": {
                "type": "search",
                "query": "rust async",
                "queries": ["rust async"],
                "sources": [{"url": "https://example.com/rust", "title": "Rust async guide"}]
            }
        })
    );
}

/// Sanitized live You.com `GET /v1/search` responses, extracted from
/// `cassettes/messages_multiround/sequential-web-search-qwen3-nonstreaming.yaml`
/// with `cassettes/extract_you_search_fixture.py`. That cassette was recorded
/// while the gateway forwarded You.com's `results` and `metadata` verbatim, so
/// the fixtures carry the provider's real field set: `original_thumbnail_url`
/// alongside `thumbnail_url` / `favicon_url`, results without `page_age`, and a
/// response whose `results` has no `news` section at all. Only `search_uuid`
/// and `latency` were sanitized and the result lists truncated.
const YOU_SEARCH_RESPONSE_FIXTURE: &str = include_str!("fixtures/you_search_response.json");
const YOU_SEARCH_RESPONSE_WITHOUT_NEWS_FIXTURE: &str = include_str!("fixtures/you_search_response_without_news.json");

/// Fields You.com returns that the typed normalization deliberately drops.
const YOU_COSMETIC_FIELDS: [&str; 3] = ["thumbnail_url", "original_thumbnail_url", "favicon_url"];

async fn execute_recorded_you_response(fixture: &serde_json::Value, query: &str) -> (WebSearchHandler, ToolOutput) {
    let (base_url, _captured, _handle) = spawn_mock_you_with_response(StatusCode::OK, fixture.clone()).await;
    let handler =
        WebSearchHandler::with_api_key(Arc::new(reqwest::Client::new()), "secret-you-key".to_owned(), &base_url);
    let arguments = serde_json::json!({ "query": query }).to_string();
    let output = handler
        .execute("call_search", "web_search", &arguments, &WebSearchToolParam::default())
        .await
        .unwrap();
    (handler, output)
}

#[tokio::test]
async fn web_search_handler_normalizes_recorded_you_response() {
    let fixture: serde_json::Value = serde_json::from_str(YOU_SEARCH_RESPONSE_FIXTURE).unwrap();
    let query = fixture["metadata"]["query"].as_str().unwrap();
    let (handler, output) = execute_recorded_you_response(&fixture, query).await;
    let output_json: serde_json::Value = serde_json::from_str(&output.output).unwrap();

    let mut seen_cosmetic_fields = std::collections::BTreeSet::new();
    for section in ["web", "news"] {
        let expected = fixture["results"][section].as_array().unwrap();
        let actual = output_json["results"][section].as_array().unwrap();
        assert_eq!(actual.len(), expected.len(), "{section} result count");
        for (expected, actual) in expected.iter().zip(actual) {
            let expected_object = expected.as_object().unwrap();
            let actual_object = actual.as_object().unwrap();
            for (field, value) in expected_object {
                if YOU_COSMETIC_FIELDS.contains(&field.as_str()) {
                    seen_cosmetic_fields.insert(field.as_str());
                    assert!(!actual_object.contains_key(field), "{section}.{field} is cosmetic");
                } else if value.as_array().is_some_and(Vec::is_empty) {
                    assert!(
                        !actual_object.contains_key(field),
                        "{section}.{field} empty list is elided"
                    );
                } else {
                    assert_eq!(actual_object.get(field), Some(value), "{section}.{field}");
                }
            }
            let unexpected: Vec<&String> = actual_object
                .keys()
                .filter(|key| !expected_object.contains_key(*key))
                .collect();
            assert!(unexpected.is_empty(), "{section} gained fields {unexpected:?}");
        }
    }
    assert_eq!(
        seen_cosmetic_fields.into_iter().collect::<Vec<_>>(),
        ["favicon_url", "original_thumbnail_url", "thumbnail_url"],
        "recorded fixture must exercise every cosmetic field"
    );
    assert_eq!(output_json["metadata"], serde_json::json!([fixture["metadata"]]));

    let call = FunctionToolCall {
        async_execution: false,
        agent: None,
        id: "fc_search".to_owned(),
        call_id: "call_search".to_owned(),
        name: "web_search".to_owned(),
        namespace: None,
        arguments: serde_json::json!({ "query": query }).to_string(),
        status: MessageStatus::Completed,
    };
    let public = handler
        .public_output(
            &call,
            &output,
            GatewayCallStatus::Completed,
            &WebSearchToolParam::default(),
        )
        .expect("web_search_call public output");
    let public = serde_json::to_value(&public).unwrap();
    let expected_sources: Vec<serde_json::Value> = ["web", "news"]
        .into_iter()
        .flat_map(|section| fixture["results"][section].as_array().unwrap().iter())
        .map(|result| serde_json::json!({"url": result["url"], "title": result["title"]}))
        .collect();
    assert_eq!(public["action"]["sources"], serde_json::Value::Array(expected_sources));
}

#[tokio::test]
async fn web_search_handler_tolerates_recorded_you_response_without_news() {
    let fixture: serde_json::Value = serde_json::from_str(YOU_SEARCH_RESPONSE_WITHOUT_NEWS_FIXTURE).unwrap();
    assert!(
        fixture["results"].get("news").is_none(),
        "fixture must lack a news section"
    );
    let query = fixture["metadata"]["query"].as_str().unwrap();
    let (_handler, output) = execute_recorded_you_response(&fixture, query).await;
    let output_json: serde_json::Value = serde_json::from_str(&output.output).unwrap();

    assert_eq!(output_json["results"]["news"], serde_json::json!([]));
    let expected_web = fixture["results"]["web"].as_array().unwrap();
    let actual_web = output_json["results"]["web"].as_array().unwrap();
    assert_eq!(actual_web.len(), expected_web.len());
    for (expected, actual) in expected_web.iter().zip(actual_web) {
        assert_eq!(actual["url"], expected["url"]);
        assert_eq!(actual["title"], expected["title"]);
        assert_eq!(actual["snippets"], expected["snippets"]);
        assert_eq!(actual.get("page_age"), expected.get("page_age"));
        assert!(actual.get("favicon_url").is_none());
    }
    assert_eq!(output_json["metadata"], serde_json::json!([fixture["metadata"]]));
}

fn web_search_function_call_response() -> support::MockResponse {
    support::MockResponse::Json(
        serde_json::json!({
            "id": "resp_tool_call",
            "object": "response",
            "created_at": 0,
            "model": "test-model",
            "status": "completed",
            "output": [{
                "id": "fc_search",
                "type": "function_call",
                "call_id": "call_search",
                "name": "web_search",
                "arguments": "{\"query\":\"rust async\",\"count\":2}",
                "status": "completed"
            }],
            "usage": null,
            "incomplete_details": null,
            "error": null,
            "previous_response_id": null,
            "conversation_id": null,
            "instructions": null
        })
        .to_string(),
    )
}

fn two_web_search_function_call_response() -> support::MockResponse {
    support::MockResponse::Json(
        serde_json::json!({
            "id": "resp_two_tool_calls",
            "object": "response",
            "created_at": 0,
            "model": "test-model",
            "status": "completed",
            "output": [
                {
                    "id": "fc_search_1",
                    "type": "function_call",
                    "call_id": "call_search_1",
                    "name": "web_search",
                    "arguments": "{\"query\":\"rust async\",\"count\":2}",
                    "status": "completed"
                },
                {
                    "id": "fc_search_2",
                    "type": "function_call",
                    "call_id": "call_search_2",
                    "name": "web_search",
                    "arguments": "{\"query\":\"tokio streams\",\"count\":2}",
                    "status": "completed"
                }
            ],
            "usage": null,
            "incomplete_details": null,
            "error": null,
            "previous_response_id": null,
            "conversation_id": null,
            "instructions": null
        })
        .to_string(),
    )
}

fn many_web_search_function_call_response(count: usize) -> support::MockResponse {
    let output: Vec<serde_json::Value> = (0..count)
        .map(|index| {
            serde_json::json!({
                "id": format!("fc_search_{index}"),
                "type": "function_call",
                "call_id": format!("call_search_{index}"),
                "name": "web_search",
                "arguments": format!(r#"{{"query":"rust async {index}","count":2}}"#),
                "status": "completed"
            })
        })
        .collect();
    support::MockResponse::Json(
        serde_json::json!({
            "id": "resp_many_tool_calls",
            "object": "response",
            "created_at": 0,
            "model": "test-model",
            "status": "completed",
            "output": output,
            "usage": null,
            "incomplete_details": null,
            "error": null,
            "previous_response_id": null,
            "conversation_id": null,
            "instructions": null
        })
        .to_string(),
    )
}

fn malformed_web_search_function_call_response() -> support::MockResponse {
    support::MockResponse::Json(
        serde_json::json!({
            "id": "resp_bad_tool_call",
            "object": "response",
            "created_at": 0,
            "model": "test-model",
            "status": "completed",
            "output": [{
                "id": "fc_search_bad",
                "type": "function_call",
                "call_id": "call_search_bad",
                "name": "web_search",
                "arguments": "{not json",
                "status": "completed"
            }],
            "usage": null,
            "incomplete_details": null,
            "error": null,
            "previous_response_id": null,
            "conversation_id": null,
            "instructions": null
        })
        .to_string(),
    )
}

fn sse_response(events: impl IntoIterator<Item = serde_json::Value>) -> support::MockResponse {
    let mut body = String::new();
    for event in events {
        body.push_str("data: ");
        body.push_str(&serde_json::to_string(&event).unwrap());
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");
    support::MockResponse::Sse(body)
}

fn web_search_function_call_sse_response(call_id: &str) -> support::MockResponse {
    let item_id = format!("fc_{call_id}");
    sse_response([
        serde_json::json!({
            "type": "response.created",
            "response": {"id": "resp_tool_call", "status": "in_progress", "usage": null}
        }),
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": item_id,
                "type": "function_call",
                "call_id": call_id,
                "name": "web_search",
                "arguments": "",
                "status": "in_progress"
            }
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.done",
            "item_id": item_id,
            "output_index": 0,
            "call_id": call_id,
            "name": "web_search",
            "arguments": "{\"query\":\"rust async\",\"count\":2}"
        }),
        serde_json::json!({
            "type": "provider.gateway_metadata",
            "output_index": 0,
            "metadata": {"trace_id": "trace_search"}
        }),
        serde_json::json!({
            "type": "response.completed",
            "response": {"id": "resp_tool_call", "status": "completed", "usage": null}
        }),
    ])
}

fn web_search_function_call_sse_response_with_name_only_on_done() -> support::MockResponse {
    sse_response([
        serde_json::json!({
            "type": "response.created",
            "response": {"id": "resp_tool_call", "status": "in_progress", "usage": null}
        }),
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": "fc_search",
                "type": "function_call",
                "call_id": "call_search",
                "arguments": "",
                "status": "in_progress"
            }
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta",
            "item_id": "fc_search",
            "output_index": 0,
            "call_id": "call_search",
            "delta": "{\"query\":\"rust async\",\"count\":2}"
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.done",
            "item_id": "fc_search",
            "output_index": 0,
            "call_id": "call_search",
            "name": "web_search",
            "arguments": "{\"query\":\"rust async\",\"count\":2}"
        }),
        serde_json::json!({
            "type": "response.completed",
            "response": {"id": "resp_tool_call", "status": "completed", "usage": null}
        }),
    ])
}

fn text_sse_response(text: &str) -> support::MockResponse {
    sse_response([
        serde_json::json!({
            "type": "response.created",
            "response": {"id": "resp_final", "status": "in_progress", "usage": null}
        }),
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": "msg_final",
                "type": "message",
                "role": "assistant",
                "status": "in_progress",
                "content": []
            }
        }),
        serde_json::json!({
            "type": "response.output_text.delta",
            "item_id": "msg_final",
            "output_index": 0,
            "content_index": 0,
            "delta": text
        }),
        serde_json::json!({
            "type": "response.completed",
            "response": {"id": "resp_final", "status": "completed", "usage": null}
        }),
    ])
}

fn text_sse_response_with_output_index(text: &str, output_index: u32) -> support::MockResponse {
    sse_response([
        serde_json::json!({
            "type": "response.created",
            "response": {"id": "resp_final", "status": "in_progress", "usage": null}
        }),
        serde_json::json!({
            "type": "response.in_progress",
            "response": {"id": "resp_final", "status": "in_progress", "usage": null}
        }),
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": output_index,
            "item": {
                "id": "msg_final",
                "type": "message",
                "role": "assistant",
                "status": "in_progress",
                "content": []
            }
        }),
        serde_json::json!({
            "type": "response.output_text.delta",
            "item_id": "msg_final",
            "output_index": output_index,
            "content_index": 0,
            "delta": text
        }),
        serde_json::json!({
            "type": "response.output_item.done",
            "output_index": output_index,
            "item": {
                "id": "msg_final",
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": text, "annotations": []}]
            }
        }),
        serde_json::json!({
            "type": "response.completed",
            "response": {"id": "resp_final", "status": "completed", "usage": null}
        }),
    ])
}

fn two_messages_then_web_search_sse_response() -> support::MockResponse {
    sse_response([
        serde_json::json!({
            "type": "response.created",
            "response": {"id": "resp_mid", "status": "in_progress", "usage": null}
        }),
        serde_json::json!({
            "type": "response.in_progress",
            "response": {"id": "resp_mid", "status": "in_progress", "usage": null}
        }),
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {"id": "msg_mid_0", "type": "message", "role": "assistant", "status": "in_progress", "content": []}
        }),
        serde_json::json!({
            "type": "response.output_text.delta",
            "item_id": "msg_mid_0",
            "output_index": 0,
            "content_index": 0,
            "delta": "First result."
        }),
        serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "msg_mid_0",
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": "First result.", "annotations": []}]
            }
        }),
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 1,
            "item": {"id": "msg_mid_1", "type": "message", "role": "assistant", "status": "in_progress", "content": []}
        }),
        serde_json::json!({
            "type": "response.output_text.delta",
            "item_id": "msg_mid_1",
            "output_index": 1,
            "content_index": 0,
            "delta": "Second result."
        }),
        serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 1,
            "item": {
                "id": "msg_mid_1",
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": "Second result.", "annotations": []}]
            }
        }),
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 2,
            "item": {
                "id": "fc_search_mid",
                "type": "function_call",
                "call_id": "call_search_mid",
                "name": "web_search",
                "arguments": "",
                "status": "in_progress"
            }
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.done",
            "item_id": "fc_search_mid",
            "output_index": 2,
            "call_id": "call_search_mid",
            "name": "web_search",
            "arguments": "{\"query\":\"tokio streams\",\"count\":2}"
        }),
        serde_json::json!({
            "type": "response.completed",
            "response": {"id": "resp_mid", "status": "completed", "usage": null}
        }),
    ])
}

fn mixed_web_search_and_client_function_response() -> support::MockResponse {
    support::MockResponse::Json(
        serde_json::json!({
            "id": "resp_mixed_tool_call",
            "object": "response",
            "created_at": 0,
            "model": "test-model",
            "status": "completed",
            "output": [
                {
                    "id": "fc_search",
                    "type": "function_call",
                    "call_id": "call_search",
                    "name": "web_search",
                    "arguments": "{\"query\":\"rust async\",\"count\":2}",
                    "status": "completed"
                },
                {
                    "id": "fc_weather",
                    "type": "function_call",
                    "call_id": "call_weather",
                    "name": "get_weather",
                    "arguments": "{\"city\":\"San Francisco\"}",
                    "status": "completed"
                }
            ],
            "usage": null,
            "incomplete_details": null,
            "error": null,
            "previous_response_id": null,
            "conversation_id": null,
            "instructions": null
        })
        .to_string(),
    )
}

fn mixed_web_search_and_client_function_sse_response() -> support::MockResponse {
    sse_response([
        serde_json::json!({
            "type": "response.created",
            "response": {"id": "resp_mixed_tool_call", "status": "in_progress", "usage": null}
        }),
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": "fc_search",
                "type": "function_call",
                "call_id": "call_search",
                "name": "web_search",
                "arguments": "",
                "status": "in_progress"
            }
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.done",
            "item_id": "fc_search",
            "output_index": 0,
            "call_id": "call_search",
            "name": "web_search",
            "arguments": "{\"query\":\"rust async\",\"count\":2}"
        }),
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 1,
            "item": {
                "id": "fc_weather",
                "type": "function_call",
                "call_id": "call_weather",
                "arguments": "",
                "status": "in_progress"
            }
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.done",
            "item_id": "fc_weather",
            "output_index": 1,
            "call_id": "call_weather",
            "name": "get_weather",
            "arguments": "{\"city\":\"San Francisco\"}"
        }),
        serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 1,
            "item": {
                "id": "fc_weather",
                "type": "function_call",
                "call_id": "call_weather",
                "name": "get_weather",
                "arguments": "{\"city\":\"San Francisco\"}",
                "status": "completed"
            }
        }),
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 2,
            "item": {
                "id": "fc_search_second",
                "type": "function_call",
                "call_id": "call_search_second",
                "name": "web_search",
                "arguments": "",
                "status": "in_progress"
            }
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.done",
            "item_id": "fc_search_second",
            "output_index": 2,
            "call_id": "call_search_second",
            "name": "web_search",
            "arguments": "{\"query\":\"tokio streams\",\"count\":2}"
        }),
        serde_json::json!({
            "type": "response.completed",
            "response": {"id": "resp_mixed_tool_call", "status": "completed", "usage": null}
        }),
    ])
}

fn text_response_with_usage(text: &str, input_tokens: i64, output_tokens: i64) -> support::MockResponse {
    let id_suffix = text.replace(' ', "_");
    support::MockResponse::Json(
        serde_json::json!({
            "id": format!("resp_upstream_{id_suffix}"),
            "object": "response",
            "created_at": 0,
            "model": "test-model",
            "status": "completed",
            "output": [{
                "id": format!("msg_upstream_{id_suffix}"),
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{
                    "type": "output_text",
                    "text": text,
                    "annotations": []
                }]
            }],
            "usage": {
                "input_tokens": input_tokens,
                "output_tokens": output_tokens,
                "total_tokens": input_tokens + output_tokens,
                "input_tokens_details": {"cached_tokens": 1},
                "output_tokens_details": {"reasoning_tokens": 2}
            },
            "incomplete_details": null,
            "error": null,
            "previous_response_id": null,
            "conversation_id": null,
            "instructions": null
        })
        .to_string(),
    )
}

fn web_search_function_call_response_with_usage(input_tokens: i64, output_tokens: i64) -> support::MockResponse {
    support::MockResponse::Json(
        serde_json::json!({
            "id": "resp_tool_call",
            "object": "response",
            "created_at": 0,
            "model": "test-model",
            "status": "completed",
            "output": [{
                "id": "fc_search",
                "type": "function_call",
                "call_id": "call_search",
                "name": "web_search",
                "arguments": "{\"query\":\"rust async\",\"count\":2}",
                "status": "completed"
            }],
            "usage": {
                "input_tokens": input_tokens,
                "output_tokens": output_tokens,
                "total_tokens": input_tokens + output_tokens,
                "input_tokens_details": {"cached_tokens": 3},
                "output_tokens_details": {"reasoning_tokens": 4}
            },
            "incomplete_details": null,
            "error": null,
            "previous_response_id": null,
            "conversation_id": null,
            "instructions": null
        })
        .to_string(),
    )
}

async fn build_exec_ctx(llm_url: &str, you_url: String) -> Arc<ExecutionContext> {
    let pool = support::setup_pool().await;
    let conv_handler = ConversationHandler::new(ConversationStore::new(Arc::clone(&pool)));
    let resp_handler = ResponseHandler::new(ResponseStore::new(pool));
    let client = Arc::new(reqwest::Client::new());
    Arc::new(
        TestContext::new(llm_url.to_owned())
            .handlers(conv_handler, resp_handler)
            .client(Arc::clone(&client))
            .gateway_executor(Arc::new(WebSearchHandler::with_api_key(
                client,
                "secret-you-key".to_owned(),
                &you_url,
            )))
            .build()
            .await,
    )
}

fn json_object_text_config() -> ResponseTextConfig {
    serde_json::from_value(serde_json::json!({
        "format": {"type": "json_object"},
        "verbosity": "low"
    }))
    .unwrap()
}

#[tokio::test]
async fn cache_retention_hints_survive_every_gateway_tool_round() {
    for backend in [
        ServingHintsBackend::VllmKvHints,
        ServingHintsBackend::Dynamo,
        ServingHintsBackend::Vllm,
    ] {
        for priority in [None, Some(0)] {
            for stream in [false, true] {
                assert_cache_hints_round_trip(backend, priority, stream).await;
            }
        }
    }
}

async fn assert_cache_hints_round_trip(backend: ServingHintsBackend, priority: Option<i32>, stream: bool) {
    let (you_url, mut captured_you, you) = spawn_mock_you().await;
    let responses = if stream {
        vec![
            web_search_function_call_sse_response("call_search"),
            text_sse_response("done"),
        ]
    } else {
        vec![web_search_function_call_response(), support::text_response("done")]
    };
    let model = support::MockServer::start_deque(responses).await;
    let mut exec = build_exec_ctx(model.url(), you_url).await;
    Arc::get_mut(&mut exec)
        .unwrap()
        .responses_config
        .prompt_cache_options_supported = true;
    Arc::get_mut(&mut exec).unwrap().model_capabilities = ModelCapabilities::new(BTreeMap::from([(
        "test-model".into(),
        ModelOverride {
            serving_hints_backend: Some(backend),
            tool_request_priority: Some(80),
            ..Default::default()
        },
    )]));
    let options = serde_json::json!({"mode":"explicit","ttl":"30m"});
    let parts = serde_json::json!([
        {"type":"input_text","text":"look up rust async","prompt_cache_breakpoint":{"mode":"explicit"}},
        {"type":"input_image","image_url":"data:image/png;base64,AQ==","detail":"auto",
            "prompt_cache_breakpoint":{"mode":"explicit"}},
        {"type":"input_text","text":"unmarked suffix"}
    ]);
    let request: RequestPayload = serde_json::from_value(serde_json::json!({
        "model":"test-model", "input":[{"role":"user","content":parts}], "store":true, "stream":stream,
        "tools":[{"type":"web_search_preview"}], "prompt_cache_options":options, "prompt_cache_retention":"24h",
        "priority":priority, "session_id":"tenant/user/session", "cache_salt":"user-a",
        "nvext":{"agent_hints":{"osl":256,"speculative_prefill":false},"extra_fields":["timing"]}
    }))
    .unwrap();
    match ExecuteRequest::new(request, exec).run().await.unwrap() {
        Either::Left(response) => assert_eq!(response.status, "completed"),
        Either::Right(events) => {
            let events: Vec<_> = events.collect().await;
            assert!(events.iter().any(|event| event.contains("response.completed")));
            assert!(!events.iter().any(|event| event.contains("\"type\":\"error\"")));
        }
    }
    captured_you.recv().await.unwrap();
    let requests = model.request_bodies().await;
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request["input"][0]["content"], parts);
        assert_eq!(request["prompt_cache_options"], options);
        assert_eq!(request["prompt_cache_retention"], "24h");
        assert_eq!(request["nvext"]["agent_hints"]["osl"], 256);
        assert_eq!(request["nvext"]["agent_hints"]["speculative_prefill"], false);
        if backend == ServingHintsBackend::Dynamo {
            assert_eq!(request["nvext"]["agent_hints"]["priority"], priority.unwrap_or(80));
            assert_eq!(request["nvext"]["cache_salt"], "user-a");
            assert!(request.get("session_id").is_none());
            assert!(request.get("priority").is_none());
        } else {
            assert_eq!(request["priority"], priority.unwrap_or(80));
            assert_eq!(request["session_id"], "tenant/user/session");
            assert_eq!(request["cache_salt"], "user-a");
        }
    }
    assert!(
        requests[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "function_call_output")
    );
    for headers in model.request_headers().await {
        assert_eq!(
            headers.get("x-dynamo-session-id").map(|value| value.to_str().unwrap()),
            (backend == ServingHintsBackend::Dynamo).then_some("tenant/user/session")
        );
    }
    you.abort();
}

fn assert_request_config_is_preserved(request_bodies: &[serde_json::Value]) {
    assert_eq!(request_bodies[0]["tools"][0]["name"], "web_search");
    assert_eq!(request_bodies[0]["max_output_tokens"], 1024);
    assert_eq!(request_bodies[0]["prompt_cache_key"], "workspace-a");
    assert_eq!(request_bodies[1]["prompt_cache_key"], "workspace-a");
    assert!(request_bodies.iter().all(|body| body["service_tier"] == "priority"));
    assert!(
        request_bodies
            .iter()
            .all(|body| body["prompt_cache_retention"] == "24h")
    );
    assert_eq!(request_bodies[0]["reasoning"], serde_json::json!({"effort": "high"}));
    assert_eq!(request_bodies[1]["reasoning"], request_bodies[0]["reasoning"]);
    assert_eq!(
        request_bodies[0]["text"],
        serde_json::to_value(json_object_text_config()).unwrap()
    );
    assert_eq!(request_bodies[1]["text"], request_bodies[0]["text"]);
}

#[tokio::test]
async fn execute_runs_web_search_and_sends_tool_output_back_to_model() {
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you().await;
    let llm = support::MockServer::start_deque(vec![
        web_search_function_call_response(),
        support::text_response("Use async carefully."),
    ])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let web_search: ResponsesTool = serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).unwrap();
    let payload = RequestPayload {
        model: "test-model".into(),
        input: ResponsesInput::Text("look up rust async".to_owned()),
        store: true,
        tools: Some(vec![web_search]),
        reasoning: Some(Box::new(
            serde_json::from_value(serde_json::json!({"effort": "high"})).unwrap(),
        )),
        text: Some(Box::new(json_object_text_config())),
        max_output_tokens: Some(1024),
        prompt_cache_key: Some("workspace-a".to_owned()),
        prompt_cache_retention: Some(agentic_core::types::request_response::PromptCacheRetention::TwentyFourHours),
        service_tier: Some(ServiceTier::Priority),
        ..Default::default()
    };

    let result = ExecuteRequest::new(payload, Arc::clone(&exec_ctx)).run().await.unwrap();
    let Either::Left(response) = result else {
        panic!("expected non-streaming response");
    };

    let request = captured_you.recv().await.expect("mock You.com should receive request");
    assert_eq!(request.body["query"], "rust async");

    let request_bodies = llm.request_bodies().await;
    assert_eq!(request_bodies.len(), 2);
    assert_request_config_is_preserved(&request_bodies);
    let second_input = request_bodies[1]["input"]
        .as_array()
        .expect("second request input array");
    assert_eq!(
        second_input
            .iter()
            .filter(|item| item["type"] == "function_call" && item["call_id"] == "call_search")
            .count(),
        1,
        "persisted web_search function call must not be duplicated by its public output item"
    );
    assert_eq!(
        second_input
            .iter()
            .filter(|item| item["type"] == "function_call_output" && item["call_id"] == "call_search")
            .count(),
        1,
        "persisted web_search result must not be duplicated by its public output item"
    );
    let tool_output = second_input
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .expect("second request includes web_search output");
    assert_eq!(tool_output["call_id"], "call_search");
    assert!(
        tool_output["output"]
            .as_str()
            .unwrap()
            .contains("https://example.com/rust")
    );

    let response_output = serde_json::to_value(&response.output).unwrap();
    let output_items = response_output.as_array().unwrap();
    assert!(
        !output_items
            .iter()
            .any(|item| item["type"] == "function_call" && item["name"] == "web_search"),
        "raw web_search function calls must stay internal"
    );
    let web_search_call = output_items
        .iter()
        .find(|item| item["type"] == "web_search_call")
        .expect("response output should include web_search_call item");
    assert_eq!(web_search_call["status"], "completed");
    assert_eq!(web_search_call["action"]["type"], "search");
    assert_eq!(web_search_call["action"]["query"], "rust async");
    assert_eq!(
        web_search_call["action"]["sources"][0]["url"],
        "https://example.com/rust"
    );
    assert_eq!(web_search_call["action"]["sources"][0]["title"], "Rust async guide");
    assert!(
        response
            .output
            .iter()
            .any(|item| matches!(item, OutputItem::Message(_)))
    );
}

/// The internal function schema vLLM receives for a `web_search_preview` declaration.
fn lowered_web_search_tools() -> serde_json::Value {
    serde_json::json!([{
        "type": "function",
        "name": "web_search",
        "parameters": {"type": "object", "properties": {"query": {"type": "string"}}}
    }])
}

/// Model servers echo the declarations they received. Lifecycle snapshots that carry a
/// `response` object echo the lowered schemas, and terminal snapshots may omit the keys.
fn with_lowered_tool_echo(response: support::MockResponse, lowered: &serde_json::Value) -> support::MockResponse {
    let support::MockResponse::Sse(body) = response else {
        panic!("expected an SSE fixture");
    };
    let mut out = String::new();
    for line in body.lines() {
        let Some(payload) = line.strip_prefix("data: ") else {
            continue;
        };
        if payload == "[DONE]" {
            continue;
        }
        let mut event: serde_json::Value = serde_json::from_str(payload).expect("SSE data is JSON");
        if event["type"] == "response.created" || event["type"] == "response.in_progress" {
            let response = event["response"].as_object_mut().expect("response object");
            response.insert("tools".to_owned(), lowered.clone());
            response.insert("tool_choice".to_owned(), serde_json::json!("auto"));
        }
        out.push_str("data: ");
        out.push_str(&serde_json::to_string(&event).unwrap());
        out.push_str("\n\n");
    }
    out.push_str("data: [DONE]\n\n");
    support::MockResponse::Sse(out)
}

fn builtin_tool_payload(stream: bool) -> RequestPayload {
    serde_json::from_value(serde_json::json!({
        "model": "test-model",
        "input": "look up rust async",
        "store": true,
        "stream": stream,
        "tool_choice": "required",
        "tools": [
            {"type": "web_search_preview"},
            {
                "type": "function",
                "name": "get_weather",
                "description": "Get the current weather for a city.",
                "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}
            }
        ]
    }))
    .expect("built-in tool request")
}

fn assert_public_tool_metadata(response: &serde_json::Value, public_tools: &serde_json::Value, context: &str) {
    assert_eq!(response["tools"], *public_tools, "{context} tools");
    assert!(
        !response["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["type"] == "function" && tool["name"] == "web_search"),
        "the internal web_search function schema must not reach the client: {context}"
    );
}

#[tokio::test]
async fn builtin_tool_declarations_stay_public_in_streaming_lifecycle() {
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you().await;
    let lowered = lowered_web_search_tools();
    let llm = support::MockServer::start_deque(vec![
        with_lowered_tool_echo(web_search_function_call_sse_response("call_search"), &lowered),
        with_lowered_tool_echo(text_sse_response("Use async carefully."), &lowered),
    ])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let payload = builtin_tool_payload(true);
    let public_tools = serde_json::to_value(&payload.tools).unwrap();

    let result = ExecuteRequest::new(payload, Arc::clone(&exec_ctx)).run().await.unwrap();
    let Either::Right(stream) = result else {
        panic!("expected streaming response");
    };
    let chunks: Vec<String> = stream.collect().await;
    captured_you
        .recv()
        .await
        .expect("mock You.com should receive the search");

    let events = streamed_sse_events(&chunks);
    let mut snapshots = 0;
    for event in &events {
        let Some(response) = event.get("response") else {
            continue;
        };
        snapshots += 1;
        let context = event["type"].as_str().unwrap_or_default().to_owned();
        assert_public_tool_metadata(response, &public_tools, &context);
        assert_eq!(
            response["tool_choice"],
            serde_json::json!("required"),
            "the submitted selector must be reported: {context}"
        );
    }
    assert!(snapshots >= 2, "expected creation and terminal snapshots");

    // Inference still receives the lowered function schema, so routing is unchanged.
    let request_bodies = llm.request_bodies().await;
    assert_eq!(request_bodies.len(), 2);
    assert_eq!(request_bodies[0]["tools"][0]["name"], "web_search");
}

#[tokio::test]
async fn builtin_tool_declarations_are_inserted_when_the_model_server_omits_them() {
    let (you_url, _captured_you, _you_handle) = spawn_mock_you().await;
    // Recorded gateway turns exist where the terminal frame carries no `tools` key at all,
    // for example `cassettes/web_search/web-search-gateway-*-streaming.yaml`.
    let llm = support::MockServer::start_deque(vec![text_sse_response("Use async carefully.")]).await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let payload = builtin_tool_payload(true);
    let public_tools = serde_json::to_value(&payload.tools).unwrap();

    let result = ExecuteRequest::new(payload, Arc::clone(&exec_ctx)).run().await.unwrap();
    let Either::Right(stream) = result else {
        panic!("expected streaming response");
    };
    let chunks: Vec<String> = stream.collect().await;

    let events = streamed_sse_events(&chunks);
    let mut snapshots = 0;
    for event in &events {
        let Some(response) = event.get("response") else {
            continue;
        };
        snapshots += 1;
        assert_public_tool_metadata(response, &public_tools, event["type"].as_str().unwrap_or_default());
    }
    assert!(snapshots >= 2, "expected creation and terminal snapshots");
}

#[tokio::test]
async fn builtin_tool_declarations_stay_public_in_json_and_stored_responses() {
    let (you_url, _captured_you, _you_handle) = spawn_mock_you().await;
    let llm = support::MockServer::start_deque(vec![
        web_search_function_call_response(),
        support::text_response("Use async carefully."),
    ])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let payload = builtin_tool_payload(false);
    let public_tools = serde_json::to_value(&payload.tools).unwrap();

    let result = ExecuteRequest::new(payload, Arc::clone(&exec_ctx)).run().await.unwrap();
    let Either::Left(response) = result else {
        panic!("expected non-streaming response");
    };

    assert_public_tool_metadata(
        &serde_json::to_value(&response).unwrap(),
        &public_tools,
        "terminal payload",
    );
    assert_eq!(response.tool_choice, Some(ToolChoice::Required));
    let stored = exec_ctx.resp_handler.get_snapshot(&response.id).await.unwrap();
    assert_eq!(stored.tool_choice, Some(ToolChoice::Required));
    assert_public_tool_metadata(
        &serde_json::to_value(&stored).unwrap(),
        &public_tools,
        "stored response",
    );
}

/// One client request that declares a built-in, a function, a custom, and a namespace tool.
fn mixed_kind_payload(stream: bool) -> RequestPayload {
    serde_json::from_value(serde_json::json!({
        "model": "test-model",
        "input": "look up rust async",
        "store": true,
        "stream": stream,
        "tools": [
            {"type": "web_search_preview"},
            {
                "type": "function",
                "name": "get_weather",
                "description": "Get the current weather for a city.",
                "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}
            },
            {"type": "custom", "name": "set_temperature_unit", "description": "Set the preferred temperature unit."},
            {
                "type": "namespace",
                "name": "weather_tools",
                "description": "Demo weather tools.",
                "tools": [{
                    "type": "function",
                    "name": "get_forecast",
                    "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
                }]
            }
        ]
    }))
    .expect("mixed-kind request")
}

/// The lowered function schemas the model server receives and echoes for [`mixed_kind_payload`].
fn lowered_mixed_kind_tools() -> serde_json::Value {
    serde_json::json!([
        {
            "type": "function", "name": "web_search",
            "parameters": {"type": "object", "properties": {"query": {"type": "string"}}}
        },
        {
            "type": "function", "name": "get_weather",
            "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
        },
        {"type": "function", "name": "set_temperature_unit", "parameters": {"type": "object"}},
        {
            "type": "function",
            "name": model_visible_namespace_member_name("weather_tools", "get_forecast"),
            "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
        }
    ])
}

#[tokio::test]
async fn builtin_tool_declarations_stay_public_for_mixed_tool_kinds() {
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you().await;
    let lowered = lowered_mixed_kind_tools();
    let llm = support::MockServer::start_deque(vec![
        with_lowered_tool_echo(web_search_function_call_sse_response("call_search"), &lowered),
        with_lowered_tool_echo(text_sse_response("Use async carefully."), &lowered),
    ])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let payload = mixed_kind_payload(true);
    let public_tools = serde_json::to_value(&payload.tools).unwrap();
    let public_kinds: Vec<&str> = public_tools
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["type"].as_str().expect("declaration kind"))
        .collect();
    assert_eq!(public_kinds, ["web_search_preview", "function", "custom", "namespace"]);

    let result = ExecuteRequest::new(payload, Arc::clone(&exec_ctx)).run().await.unwrap();
    let Either::Right(stream) = result else {
        panic!("expected streaming response");
    };
    let chunks: Vec<String> = stream.collect().await;
    captured_you
        .recv()
        .await
        .expect("mock You.com should receive the search");

    let events = streamed_sse_events(&chunks);
    let mut snapshots = 0;
    let mut terminal = None;
    for event in &events {
        let Some(response) = event.get("response") else {
            continue;
        };
        snapshots += 1;
        let context = event["type"].as_str().unwrap_or_default();
        assert_eq!(response["tools"], public_tools, "{context} tools");
        if context == "response.completed" {
            terminal = Some(response.clone());
        }
    }
    assert!(snapshots >= 2, "expected creation and terminal snapshots");

    // The public output keeps the built-in call and the answer, and never the internal
    // `web_search` function call.
    let terminal = terminal.expect("completed snapshot");
    let output = terminal["output"].as_array().expect("terminal output");
    let public_output_kinds: Vec<&str> = output
        .iter()
        .filter_map(|item| item["type"].as_str())
        .filter(|kind| *kind != "reasoning")
        .collect();
    assert_eq!(public_output_kinds, ["web_search_call", "message"]);
    let payload: ResponsePayload = serde_json::from_value(terminal).expect("terminal payload");
    let stored = exec_ctx.resp_handler.get_snapshot(&payload.id).await.unwrap();
    assert_eq!(
        serde_json::to_value(&stored).unwrap()["tools"],
        public_tools,
        "stored response tools"
    );

    // Inference receives one lowered function schema per declaration, including the
    // flattened namespace member, and never the public declaration forms.
    let request_bodies = llm.request_bodies().await;
    assert_eq!(request_bodies.len(), 2);
    let upstream_names: Vec<&str> = request_bodies[0]["tools"]
        .as_array()
        .expect("upstream tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(
        upstream_names,
        [
            "web_search",
            "get_weather",
            "set_temperature_unit",
            &model_visible_namespace_member_name("weather_tools", "get_forecast")
        ]
    );
    assert!(
        request_bodies[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| tool["type"] == "function"),
        "every declaration is lowered to a function schema upstream"
    );
}

/// An upstream turn that stops on an output-token limit. Its lifecycle snapshots omit the
/// declaration fields entirely, so the gateway has to report the submitted ones itself.
fn incomplete_terminal_sse_response() -> support::MockResponse {
    support::sse_omitting_tool_declarations(sse_response([
        serde_json::json!({
            "type": "response.created",
            "response": {"id": "resp_incomplete", "status": "in_progress", "usage": null}
        }),
        serde_json::json!({
            "type": "response.in_progress",
            "response": {"id": "resp_incomplete", "status": "in_progress", "usage": null}
        }),
        serde_json::json!({
            "type": "response.incomplete",
            "response": {
                "id": "resp_incomplete", "status": "incomplete", "output": [],
                "incomplete_details": {"reason": "max_output_tokens"}, "usage": null
            }
        }),
    ]))
}

#[tokio::test]
async fn builtin_tool_declarations_stay_public_on_incomplete_terminal_frames() {
    let (you_url, _captured_you, _you_handle) = spawn_mock_you().await;
    let llm = support::MockServer::start_deque(vec![incomplete_terminal_sse_response()]).await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let mut payload = builtin_tool_payload(true);
    payload.tool_choice = Some(ToolChoice::Required);
    let public_tools = serde_json::to_value(&payload.tools).unwrap();

    let result = ExecuteRequest::new(payload, Arc::clone(&exec_ctx)).run().await.unwrap();
    let Either::Right(stream) = result else {
        panic!("expected streaming response");
    };
    let chunks: Vec<String> = stream.collect().await;

    let events = streamed_sse_events(&chunks);
    let terminal = events.last().expect("terminal frame");
    assert_eq!(terminal["type"], "response.incomplete");
    assert_eq!(terminal["response"]["status"], "incomplete");
    assert_eq!(
        terminal["response"]["incomplete_details"]["reason"],
        "max_output_tokens"
    );
    for event in &events {
        let Some(response) = event.get("response") else {
            continue;
        };
        let context = event["type"].as_str().unwrap_or_default();
        assert_public_tool_metadata(response, &public_tools, context);
        assert_eq!(
            response["tool_choice"],
            serde_json::json!("required"),
            "the submitted selector must be reported: {context}"
        );
    }
    assert_eq!(llm.request_bodies().await.len(), 1);
}

/// An upstream turn that fails before producing output. The relayed failure frame still
/// carries the response object whose declarations must stay public.
fn failed_terminal_sse_response() -> support::MockResponse {
    support::sse_omitting_tool_declarations(sse_response([
        serde_json::json!({
            "type": "response.created",
            "response": {"id": "resp_failed", "status": "in_progress", "usage": null}
        }),
        serde_json::json!({
            "type": "response.in_progress",
            "response": {"id": "resp_failed", "status": "in_progress", "usage": null}
        }),
        serde_json::json!({
            "type": "response.failed",
            "response": {
                "id": "resp_failed", "status": "failed", "output": [],
                "error": {"code": "server_error", "message": "upstream failure"}
            }
        }),
    ]))
}

#[tokio::test]
async fn builtin_tool_declarations_stay_public_on_failed_terminal_frames() {
    let (you_url, _captured_you, _you_handle) = spawn_mock_you().await;
    let llm = support::MockServer::start_deque(vec![failed_terminal_sse_response()]).await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let mut payload = builtin_tool_payload(true);
    payload.tool_choice = Some(ToolChoice::Required);
    let public_tools = serde_json::to_value(&payload.tools).unwrap();

    let result = ExecuteRequest::new(payload, Arc::clone(&exec_ctx)).run().await.unwrap();
    let Either::Right(stream) = result else {
        panic!("expected streaming response");
    };
    let chunks: Vec<String> = stream.collect().await;

    let events = streamed_sse_events(&chunks);
    let terminal = events
        .iter()
        .find(|event| event["type"] == "response.failed")
        .expect("relayed failure frame");
    assert_eq!(terminal["response"]["error"]["message"], "upstream failure");
    for event in &events {
        let Some(response) = event.get("response") else {
            continue;
        };
        let context = event["type"].as_str().unwrap_or_default();
        assert_public_tool_metadata(response, &public_tools, context);
        assert_eq!(
            response["tool_choice"],
            serde_json::json!("required"),
            "the submitted selector must be reported: {context}"
        );
    }
    assert_eq!(llm.request_bodies().await.len(), 1);
}

#[tokio::test]
async fn execute_relaxes_forced_tool_choice_after_web_search_result() {
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you().await;
    let llm = support::MockServer::start_deque(vec![
        web_search_function_call_response(),
        support::text_response("Use async carefully."),
    ])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let web_search: ResponsesTool = serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).unwrap();
    let payload = RequestPayload {
        model: "test-model".into(),
        input: ResponsesInput::Text("look up rust async".to_owned()),
        store: true,
        tools: Some(vec![web_search]),
        tool_choice: Some(ToolChoice::Required),
        max_output_tokens: Some(1024),
        service_tier: Some(ServiceTier::Priority),
        ..Default::default()
    };

    let result = ExecuteRequest::new(payload, Arc::clone(&exec_ctx)).run().await.unwrap();
    assert!(matches!(result, Either::Left(_)));
    captured_you.recv().await.expect("mock You.com should receive request");

    let request_bodies = llm.request_bodies().await;
    assert_eq!(request_bodies.len(), 2);
    assert_eq!(request_bodies[0]["tool_choice"], "required");
    assert!(request_bodies[1].get("tool_choice").is_none());
}

#[tokio::test]
async fn execute_normalizes_forced_web_search_selector_and_releases_after_search() {
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you().await;
    let llm = support::MockServer::start_deque(vec![
        web_search_function_call_response(),
        support::text_response("Use async carefully."),
    ])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let web_search: ResponsesTool = serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).unwrap();
    let selector: ToolChoice = serde_json::from_value(serde_json::json!({"type": "web_search"})).unwrap();
    let payload = RequestPayload {
        tools: Some(vec![web_search]),
        tool_choice: Some(selector),
        ..base_payload(ResponsesInput::Text("look up rust async".to_owned()))
    };

    let result = ExecuteRequest::new(payload, Arc::clone(&exec_ctx)).run().await.unwrap();
    let Either::Left(response) = result else {
        panic!("expected non-streaming response");
    };
    captured_you.recv().await.expect("mock You.com should receive request");

    let request_bodies = llm.request_bodies().await;
    assert_eq!(request_bodies.len(), 2);
    assert_eq!(
        request_bodies[0]["tool_choice"],
        serde_json::json!({"type": "function", "name": "web_search"}),
        "the public selector must normalize to the built-in function selector"
    );
    assert!(
        request_bodies[1].get("tool_choice").is_none(),
        "follow-up inference must be free to answer"
    );
    assert_eq!(
        serde_json::to_value(&response.tool_choice).unwrap(),
        serde_json::json!({"type": "web_search"}),
        "the terminal response must preserve the public selector"
    );
    let stored = exec_ctx.resp_handler.get_snapshot(&response.id).await.unwrap();
    assert_eq!(
        serde_json::to_value(&stored.tool_choice).unwrap(),
        serde_json::json!({"type": "web_search"}),
        "stored response must preserve the public selector"
    );
}

#[tokio::test]
async fn streamed_forced_web_search_selector_preserves_public_selector_and_relaxes_upstream() {
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you().await;
    let llm = support::MockServer::start_deque(vec![
        web_search_function_call_sse_response("call_search"),
        text_sse_response("Use async carefully."),
    ])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let web_search: ResponsesTool = serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).unwrap();
    let selector: ToolChoice = serde_json::from_value(serde_json::json!({"type": "web_search"})).unwrap();
    let payload = RequestPayload {
        tools: Some(vec![web_search]),
        tool_choice: Some(selector),
        stream: true,
        ..base_payload(ResponsesInput::Text("look up rust async".to_owned()))
    };

    let result = ExecuteRequest::new(payload, Arc::clone(&exec_ctx)).run().await.unwrap();
    let Either::Right(stream) = result else {
        panic!("expected streaming response");
    };
    let chunks: Vec<String> = stream.collect().await;
    captured_you.recv().await.expect("mock You.com should receive request");

    let request_bodies = llm.request_bodies().await;
    assert_eq!(request_bodies.len(), 2);
    assert_eq!(
        request_bodies[0]["tool_choice"],
        serde_json::json!({"type": "function", "name": "web_search"}),
        "the first streaming upstream request must normalize the public selector"
    );
    assert!(
        request_bodies[1].get("tool_choice").is_none(),
        "follow-up streaming inference must be free to answer"
    );

    let events = streamed_sse_events(&chunks);
    let terminal = events
        .iter()
        .find(|event| event["type"] == "response.completed")
        .expect("streaming response should contain response.completed");
    assert_eq!(
        terminal["response"]["tool_choice"],
        serde_json::json!({"type": "web_search"}),
        "terminal lifecycle event must preserve the public selector"
    );
}

#[tokio::test]
async fn forced_web_search_selector_rejects_missing_declaration_before_inference() {
    let (you_url, _captured_you, _you_handle) = spawn_mock_you().await;
    let llm = support::MockServer::start_deque(vec![]).await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let selector: ToolChoice = serde_json::from_value(serde_json::json!({"type": "web_search"})).unwrap();
    let payload = RequestPayload {
        tool_choice: Some(selector),
        ..base_payload(ResponsesInput::Text("look up rust async".to_owned()))
    };

    let error = ExecuteRequest::new(payload, Arc::clone(&exec_ctx))
        .run()
        .await
        .err()
        .expect("missing declaration should fail before inference");
    assert_eq!(error.http_status().as_u16(), 400);
    assert!(error.error_message().contains("requires a declared web_search tool"));
    assert!(llm.request_bodies().await.is_empty());
}

#[tokio::test]
async fn forced_web_search_selector_rejects_client_function_shadowing() {
    let (you_url, _captured_you, _you_handle) = spawn_mock_you().await;
    let llm = support::MockServer::start_deque(vec![]).await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let client_function: ResponsesTool = serde_json::from_value(serde_json::json!({
        "type": "function",
        "name": "web_search",
        "parameters": {"type": "object", "properties": {"query": {"type": "string"}}}
    }))
    .unwrap();
    let selector: ToolChoice = serde_json::from_value(serde_json::json!({"type": "web_search"})).unwrap();
    let payload = RequestPayload {
        tools: Some(vec![client_function]),
        tool_choice: Some(selector),
        ..base_payload(ResponsesInput::Text("look up rust async".to_owned()))
    };

    let error = ExecuteRequest::new(payload, Arc::clone(&exec_ctx))
        .run()
        .await
        .err()
        .expect("a client function must not satisfy the built-in selector");
    assert_eq!(error.http_status().as_u16(), 400);
    assert!(error.error_message().contains("requires a declared web_search tool"));
    assert!(llm.request_bodies().await.is_empty());
}

fn base_payload(input: ResponsesInput) -> RequestPayload {
    RequestPayload {
        model: "test-model".into(),
        input,
        store: true,
        max_output_tokens: Some(1024),
        service_tier: Some(ServiceTier::Priority),
        ..Default::default()
    }
}

#[tokio::test]
async fn execute_returns_mixed_client_tool_calls_without_followup_model_request() {
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you().await;
    let llm = support::MockServer::start_deque(vec![
        mixed_web_search_and_client_function_response(),
        support::text_response("continued after mixed tools"),
    ])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let web_search: ResponsesTool = serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).unwrap();
    let client_function: ResponsesTool = serde_json::from_value(serde_json::json!({
        "type": "function",
        "name": "get_weather",
        "parameters": {
            "type": "object",
            "properties": {"city": {"type": "string"}}
        }
    }))
    .unwrap();
    let payload = RequestPayload {
        tools: Some(vec![web_search, client_function]),
        ..base_payload(ResponsesInput::Text("look up rust async and weather".to_owned()))
    };

    let result = ExecuteRequest::new(payload, Arc::clone(&exec_ctx)).run().await.unwrap();
    let Either::Left(response) = result else {
        panic!("expected non-streaming response");
    };

    assert_eq!(llm.request_bodies().await.len(), 1);
    let search_request = captured_you.recv().await.expect("mock You.com should receive request");
    assert_eq!(search_request.body["query"], "rust async");
    let response_output = serde_json::to_value(&response.output).unwrap();
    let output_items = response_output.as_array().unwrap();
    assert_eq!(output_items[0]["type"], "web_search_call");
    assert_eq!(output_items[0]["action"]["query"], "rust async");
    let search_id = output_items[0]["id"].clone();
    assert!(
        !output_items
            .iter()
            .any(|item| item["type"] == "function_call" && item["name"] == "web_search"),
        "raw web_search function calls must stay internal"
    );
    let function_names: Vec<&str> = response
        .output
        .iter()
        .filter_map(|item| match item {
            OutputItem::FunctionCall(call) => Some(call.name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(function_names, ["get_weather"]);

    let continuation_payload = RequestPayload {
        previous_response_id: Some(response.id),
        ..base_payload(ResponsesInput::from(vec![InputItem::FunctionCallOutput(
            FunctionToolResultMessage {
                id: None,
                status: None,
                call_id: "call_weather".to_owned(),
                output: ToolCallOutput::Text("{\"city\":\"San Francisco\",\"temperature_c\":18}".to_owned()),
            },
        )]))
    };
    let continuation = ExecuteRequest::new(continuation_payload, exec_ctx).run().await.unwrap();
    assert!(matches!(continuation, Either::Left(_)));
    let request_bodies = llm.request_bodies().await;
    assert_eq!(request_bodies.len(), 2);
    let second_input = request_bodies[1]["input"]
        .as_array()
        .expect("second request input array");
    let tool_output = second_input
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == search_id)
        .expect("continuation lowers the stored web_search_call to its function output");
    let tool_output = tool_output["output"].as_str().unwrap();
    assert!(tool_output.contains("https://example.com/rust"));
}

/// Reasoning that leads to a search keeps its place before the search when a stored response is continued (#482).
#[tokio::test]
async fn continuation_keeps_reasoning_before_the_web_search_it_led_to() {
    let (you_url, _captured_you, _you_handle) = spawn_mock_you().await;
    let llm = support::MockServer::start_deque(vec![
        support::MockResponse::Json(
            serde_json::json!({"id": "resp_search", "object": "response", "created_at": 0, "model": "test-model",
            "status": "completed", "output": [
                {"type": "reasoning", "id": "rs_1", "summary": [],
                    "content": [{"type": "reasoning_text", "text": "look it up"}]},
                {"id": "fc_search", "type": "function_call", "call_id": "call_search", "name": "web_search",
                    "arguments": "{\"query\":\"rust async\"}", "status": "completed"}
            ]})
            .to_string(),
        ),
        support::text_response("searched"),
        support::text_response("continued"),
    ])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let web_search: ResponsesTool = serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).unwrap();
    let payload = RequestPayload {
        tools: Some(vec![web_search.clone()]),
        ..base_payload(ResponsesInput::Text("look up rust async".to_owned()))
    };
    let Either::Left(response) = ExecuteRequest::new(payload, Arc::clone(&exec_ctx)).run().await.unwrap() else {
        panic!("expected non-streaming response");
    };
    let continuation = RequestPayload {
        tools: Some(vec![web_search]),
        previous_response_id: Some(response.id),
        ..base_payload(ResponsesInput::Text("and more".to_owned()))
    };
    ExecuteRequest::new(continuation, exec_ctx).run().await.unwrap();

    // The continuation lowers the stored web_search_call from its public form, so the call's id, arguments and
    // output differ from the live round's; the order must not.
    let requests = llm.request_bodies().await;
    assert_eq!(requests.len(), 3);
    let live = support::input_item_types(&requests[1]);
    assert_eq!(live, ["message", "reasoning", "function_call", "function_call_output"]);
    assert_eq!(
        support::input_item_types(&requests[2])[..live.len()],
        live[..],
        "{:#?}",
        requests[2]["input"]
    );
    assert_eq!(requests[2]["input"][1], requests[1]["input"][1], "the same reasoning");
}

#[tokio::test]
async fn web_search_rejects_incompatible_domain_filters_before_calling_you() {
    let (base_url, mut captured, _handle) = spawn_mock_you().await;
    let handler =
        WebSearchHandler::with_api_key(Arc::new(reqwest::Client::new()), "secret-you-key".to_owned(), &base_url);
    let params = serde_json::from_value::<WebSearchToolParam>(serde_json::json!({
        "filters": {"allowed_domains": ["rust-lang.org"]}
    }))
    .expect("web search params");

    let err = handler
        .execute(
            "call_search",
            "web_search",
            r#"{"query":"rust async","exclude_domains":["example.com"]}"#,
            &params,
        )
        .await
        .expect_err("allowed_domains and exclude_domains should be rejected");

    assert!(err.to_string().contains("include_domains cannot be combined"));
    assert!(captured.try_recv().is_err());
}

#[tokio::test]
async fn execute_accumulates_usage_across_web_search_model_rounds() {
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you().await;
    let llm = support::MockServer::start_deque(vec![
        web_search_function_call_response_with_usage(10, 5),
        text_response_with_usage("Use async carefully.", 7, 3),
    ])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let web_search: ResponsesTool = serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).unwrap();
    let payload = RequestPayload {
        model: "test-model".into(),
        input: ResponsesInput::Text("look up rust async".to_owned()),
        store: true,
        tools: Some(vec![web_search]),
        max_output_tokens: Some(1024),
        service_tier: Some(ServiceTier::Priority),
        ..Default::default()
    };

    let result = ExecuteRequest::new(payload, exec_ctx).run().await.unwrap();
    let Either::Left(response) = result else {
        panic!("expected non-streaming response");
    };
    captured_you.recv().await.expect("mock You.com should receive request");

    let usage = response.usage.expect("usage should be present");
    assert_eq!(usage.input_tokens, 17);
    assert_eq!(usage.output_tokens, 8);
    assert_eq!(usage.total_tokens, 25);
    assert_eq!(usage.input_tokens_details.cached_tokens, 4);
    assert_eq!(usage.output_tokens_details.reasoning_tokens, 6);
}

#[tokio::test]
async fn stream_emits_web_search_lifecycle_events_before_final_payload() {
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you().await;
    let llm = support::MockServer::start_deque(vec![
        web_search_function_call_sse_response("call_search"),
        text_sse_response("Use async carefully."),
    ])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let web_search: ResponsesTool = serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).unwrap();
    let payload = RequestPayload {
        model: "test-model".into(),
        input: ResponsesInput::Text("look up rust async".to_owned()),
        store: true,
        tools: Some(vec![web_search]),
        stream: true,
        max_output_tokens: Some(1024),
        service_tier: Some(ServiceTier::Priority),
        ..Default::default()
    };

    let result = ExecuteRequest::new(payload, Arc::clone(&exec_ctx)).run().await.unwrap();
    let Either::Right(stream) = result else {
        panic!("expected streaming response");
    };
    let chunks: Vec<String> = stream.collect().await;
    captured_you.recv().await.expect("mock You.com should receive request");

    let json_events = streamed_sse_events(&chunks);
    let event_types: Vec<&str> = json_events.iter().filter_map(|event| event["type"].as_str()).collect();
    assert!(event_types.contains(&"response.created"));
    assert!(event_types.contains(&"response.output_text.delta"));
    assert!(
        !json_events
            .iter()
            .any(|event| event["item"]["type"] == "function_call" && event["item"]["name"] == "web_search"),
        "internal web_search function call events should not be forwarded"
    );
    let expected_types = [
        "response.output_item.added",
        "response.web_search_call.in_progress",
        "response.web_search_call.searching",
        "response.web_search_call.completed",
        "response.output_item.done",
    ];
    let mut last_index = 0;
    for expected in expected_types {
        let index = event_types
            .iter()
            .enumerate()
            .skip(last_index)
            .find_map(|(index, actual)| (*actual == expected).then_some(index))
            .unwrap_or_else(|| panic!("missing streaming event {expected}; got {event_types:?}"));
        last_index = index + 1;
    }

    let completed_event = json_events
        .iter()
        .find(|event| event["type"] == "response.completed")
        .expect("stream should include response.completed event");
    let output = completed_event["response"]["output"].as_array().unwrap();
    assert!(output.iter().any(|item| item["type"] == "web_search_call"));
    assert!(output.iter().any(|item| item["type"] == "message"));
}

fn assert_single_logical_lifecycle(json_events: &[serde_json::Value]) {
    let event_types: Vec<&str> = json_events.iter().filter_map(|event| event["type"].as_str()).collect();
    assert_eq!(
        event_types
            .iter()
            .filter(|event_type| **event_type == "response.created")
            .count(),
        1,
        "multi-round stream should expose one logical response.created: {event_types:?}"
    );
    assert_eq!(
        event_types
            .iter()
            .filter(|event_type| **event_type == "response.in_progress")
            .count(),
        1,
        "multi-round stream should expose one logical response.in_progress: {event_types:?}"
    );
}

fn assert_contiguous_sequence_numbers(json_events: &[serde_json::Value], message: &str) {
    let sequence_numbers: Vec<u64> = json_events
        .iter()
        .map(|event| {
            event["sequence_number"]
                .as_u64()
                .unwrap_or_else(|| panic!("event missing sequence_number: {event}"))
        })
        .collect();
    assert_eq!(
        sequence_numbers,
        (0..u64::try_from(sequence_numbers.len()).unwrap()).collect::<Vec<_>>(),
        "{message}"
    );
}

fn assert_output_event_indices_in_order(json_events: &[serde_json::Value], expected_events: &[(&str, u64)]) {
    let output_events: Vec<(&str, u64)> = json_events
        .iter()
        .filter_map(|event| Some((event["type"].as_str()?, event["output_index"].as_u64()?)))
        .collect();
    assert_eq!(output_events, expected_events);
}

#[tokio::test]
async fn multi_round_stream_has_single_lifecycle_and_monotonic_public_sequence() {
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you().await;
    let llm = support::MockServer::start_deque(vec![
        web_search_function_call_sse_response("call_search"),
        two_messages_then_web_search_sse_response(),
        text_sse_response_with_output_index("Use async carefully.", 0),
    ])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let web_search: ResponsesTool = serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).unwrap();
    let payload = RequestPayload {
        model: "test-model".into(),
        input: ResponsesInput::Text("look up rust async".to_owned()),
        store: true,
        tools: Some(vec![web_search]),
        stream: true,
        max_output_tokens: Some(1024),
        prompt_cache_key: Some("workspace-a".to_owned()),
        prompt_cache_retention: Some(agentic_core::types::request_response::PromptCacheRetention::TwentyFourHours),
        service_tier: Some(ServiceTier::Priority),
        ..Default::default()
    };

    let result = ExecuteRequest::new(payload, Arc::clone(&exec_ctx)).run().await.unwrap();
    let Either::Right(stream) = result else {
        panic!("expected streaming response");
    };
    let chunks: Vec<String> = stream.collect().await;
    captured_you.recv().await.expect("mock You.com should receive request");
    captured_you
        .recv()
        .await
        .expect("mock You.com should receive second request");

    let request_bodies = llm.request_bodies().await;
    assert_eq!(request_bodies.len(), 3);
    assert!(
        request_bodies
            .iter()
            .all(|body| body["prompt_cache_key"] == "workspace-a")
    );

    assert!(request_bodies.iter().all(|body| body["service_tier"] == "priority"));
    assert!(
        request_bodies
            .iter()
            .all(|body| body["prompt_cache_retention"] == "24h")
    );
    let json_events = streamed_sse_events(&chunks);
    assert_single_logical_lifecycle(&json_events);
    assert_contiguous_sequence_numbers(
        &json_events,
        "public sequence_number must be contiguous across upstream, synthetic, and terminal frames",
    );
    assert_output_event_indices_in_order(
        &json_events,
        &[
            ("response.output_item.added", 0),
            ("response.web_search_call.in_progress", 0),
            ("response.web_search_call.searching", 0),
            ("response.web_search_call.completed", 0),
            ("response.output_item.done", 0),
            ("provider.gateway_metadata", 0),
            ("response.output_item.added", 1),
            ("response.output_text.delta", 1),
            ("response.output_item.done", 1),
            ("response.output_item.added", 2),
            ("response.output_text.delta", 2),
            ("response.output_item.done", 2),
            ("response.output_item.added", 3),
            ("response.web_search_call.in_progress", 3),
            ("response.web_search_call.searching", 3),
            ("response.web_search_call.completed", 3),
            ("response.output_item.done", 3),
            ("response.output_item.added", 4),
            ("response.output_text.delta", 4),
            ("response.output_item.done", 4),
        ],
    );
}

#[tokio::test]
async fn stream_hides_web_search_function_events_when_name_arrives_on_done() {
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you().await;
    let llm = support::MockServer::start_deque(vec![
        web_search_function_call_sse_response_with_name_only_on_done(),
        text_sse_response("Use async carefully."),
    ])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let web_search: ResponsesTool = serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).unwrap();
    let payload = RequestPayload {
        model: "test-model".into(),
        input: ResponsesInput::Text("look up rust async".to_owned()),
        store: true,
        tools: Some(vec![web_search]),
        stream: true,
        max_output_tokens: Some(1024),
        service_tier: Some(ServiceTier::Priority),
        ..Default::default()
    };

    let result = ExecuteRequest::new(payload, Arc::clone(&exec_ctx)).run().await.unwrap();
    let Either::Right(stream) = result else {
        panic!("expected streaming response");
    };
    let chunks: Vec<String> = stream.collect().await;
    captured_you.recv().await.expect("mock You.com should receive request");

    let json_events = streamed_sse_events(&chunks);
    assert!(
        !json_events.iter().any(|event| {
            event["item"]["type"] == "function_call"
                || event["type"] == "response.function_call_arguments.delta"
                || event["type"] == "response.function_call_arguments.done"
        }),
        "internal web_search function call stream events should stay hidden"
    );
    let event_types: Vec<&str> = json_events.iter().filter_map(|event| event["type"].as_str()).collect();
    assert!(event_types.contains(&"response.web_search_call.in_progress"));
    assert!(event_types.contains(&"response.web_search_call.completed"));
    let completed_event = json_events
        .iter()
        .find(|event| event["type"] == "response.completed")
        .expect("stream should include response.completed event");
    let output = completed_event["response"]["output"].as_array().unwrap();
    assert!(output.iter().any(|item| item["type"] == "web_search_call"));
    assert!(output.iter().any(|item| item["type"] == "message"));
}

#[tokio::test]
async fn stream_orders_gateway_lifecycle_before_later_client_function_events() {
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you_waiting_for_two_searches().await;
    let llm = support::MockServer::start_deque(vec![mixed_web_search_and_client_function_sse_response()]).await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let web_search: ResponsesTool = serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).unwrap();
    let client_function: ResponsesTool = serde_json::from_value(serde_json::json!({
        "type": "function",
        "name": "get_weather",
        "parameters": {
            "type": "object",
            "properties": {"city": {"type": "string"}}
        }
    }))
    .unwrap();
    let payload = RequestPayload {
        model: "test-model".into(),
        input: ResponsesInput::Text("look up rust async and weather".to_owned()),
        store: true,
        tools: Some(vec![web_search, client_function]),
        stream: true,
        max_output_tokens: Some(1024),
        service_tier: Some(ServiceTier::Priority),
        ..Default::default()
    };

    let result = ExecuteRequest::new(payload, exec_ctx).run().await.unwrap();
    let Either::Right(stream) = result else {
        panic!("expected streaming response");
    };
    let chunks: Vec<String> = tokio::time::timeout(Duration::from_secs(2), stream.collect())
        .await
        .expect("interleaved gateway calls should execute concurrently");
    captured_you
        .recv()
        .await
        .expect("mock You.com should receive first request");
    captured_you
        .recv()
        .await
        .expect("mock You.com should receive second request");

    let json_events = streamed_sse_events(&chunks);
    assert_contiguous_sequence_numbers(
        &json_events,
        "mixed-call stream must retain contiguous sequence numbers",
    );
    assert!(
        json_events
            .iter()
            .any(|event| { event["item"]["type"] == "function_call" && event["item"]["name"] == "get_weather" })
    );
    assert!(
        !json_events
            .iter()
            .any(|event| { event["item"]["type"] == "function_call" && event["item"]["name"] == "web_search" })
    );

    assert_output_event_indices_in_order(
        &json_events,
        &[
            ("response.output_item.added", 0),
            ("response.web_search_call.in_progress", 0),
            ("response.web_search_call.searching", 0),
            ("response.web_search_call.completed", 0),
            ("response.output_item.done", 0),
            ("response.output_item.added", 1),
            ("response.function_call_arguments.done", 1),
            ("response.output_item.done", 1),
            ("response.output_item.added", 2),
            ("response.web_search_call.in_progress", 2),
            ("response.web_search_call.searching", 2),
            ("response.web_search_call.completed", 2),
            ("response.output_item.done", 2),
        ],
    );
}

#[tokio::test]
async fn execute_runs_multiple_web_search_calls_concurrently() {
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you_waiting_for_two_searches().await;
    let llm = support::MockServer::start_deque(vec![
        two_web_search_function_call_response(),
        support::text_response("Use async carefully."),
    ])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let web_search: ResponsesTool = serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).unwrap();
    let payload = RequestPayload {
        model: "test-model".into(),
        input: ResponsesInput::Text("look up rust async and tokio streams".to_owned()),
        store: true,
        tools: Some(vec![web_search]),
        max_output_tokens: Some(1024),
        service_tier: Some(ServiceTier::Priority),
        ..Default::default()
    };

    let result = tokio::time::timeout(Duration::from_secs(2), ExecuteRequest::new(payload, exec_ctx).run())
        .await
        .expect("gateway calls should execute concurrently instead of waiting on the first search")
        .unwrap();
    assert!(matches!(result, Either::Left(_)));

    let mut queries = Vec::new();
    for _ in 0..2 {
        let request = captured_you.recv().await.expect("mock You.com should receive request");
        queries.push(request.body["query"].as_str().unwrap().to_owned());
    }
    queries.sort();
    assert_eq!(queries, ["rust async", "tokio streams"]);
}

#[tokio::test]
async fn execute_feeds_web_search_execution_errors_back_to_model() {
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you_with_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({"error": "search backend down"}),
    )
    .await;
    let llm = support::MockServer::start_deque(vec![
        web_search_function_call_response(),
        support::text_response("I could not search live web results."),
    ])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let web_search: ResponsesTool = serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).unwrap();
    let payload = RequestPayload {
        model: "test-model".into(),
        input: ResponsesInput::Text("look up rust async".to_owned()),
        store: true,
        tools: Some(vec![web_search]),
        max_output_tokens: Some(1024),
        service_tier: Some(ServiceTier::Priority),
        ..Default::default()
    };

    let result = ExecuteRequest::new(payload, exec_ctx).run().await.unwrap();
    assert!(matches!(result, Either::Left(_)));
    captured_you.recv().await.expect("mock You.com should receive request");

    let request_bodies = llm.request_bodies().await;
    assert_eq!(request_bodies.len(), 2);
    let second_input = request_bodies[1]["input"]
        .as_array()
        .expect("second request input array");
    let tool_output = second_input
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .expect("second request includes web_search error output");
    let output_json: serde_json::Value = serde_json::from_str(tool_output["output"].as_str().unwrap()).unwrap();
    assert!(
        output_json["error"]
            .as_str()
            .unwrap()
            .contains("You.com search returned 500 Internal Server Error")
    );
}

#[tokio::test]
async fn execute_returns_incomplete_after_max_gateway_tool_rounds() {
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you().await;
    let llm_responses = (0..10)
        .map(|round| web_search_function_call_response_with_id(&format!("call_r{round}")))
        .collect();
    let llm = support::MockServer::start_deque(llm_responses).await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let web_search: ResponsesTool = serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).unwrap();
    let payload = RequestPayload {
        model: "test-model".into(),
        input: ResponsesInput::Text("look up rust async".to_owned()),
        store: true,
        tools: Some(vec![web_search]),
        max_output_tokens: Some(1024),
        service_tier: Some(ServiceTier::Priority),
        ..Default::default()
    };

    // Budget exhausted while the model keeps requesting tools → the response is
    // surfaced as status: "incomplete" (Responses API semantics), not an error.
    let result = ExecuteRequest::new(payload, exec_ctx)
        .run()
        .await
        .expect("hitting the round cap returns an incomplete response, not an error");
    let Either::Left(response) = result else {
        panic!("non-streaming request should return a payload");
    };
    assert_eq!(response.status, "incomplete");
    assert_eq!(
        response.incomplete_details.and_then(|d| d.reason).as_deref(),
        Some("gateway tool execution exceeded 10 rounds")
    );
    for _ in 0..10 {
        captured_you.recv().await.expect("mock You.com should receive request");
    }
    assert!(captured_you.try_recv().is_err());
    assert_eq!(llm.request_bodies().await.len(), 10);
}

#[tokio::test]
async fn execute_feeds_invalid_web_search_arguments_back_to_model() {
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you().await;
    let llm = support::MockServer::start_deque(vec![
        malformed_web_search_function_call_response(),
        support::text_response("I could not run that search."),
    ])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let web_search: ResponsesTool = serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).unwrap();
    let payload = RequestPayload {
        model: "test-model".into(),
        input: ResponsesInput::Text("look up rust async".to_owned()),
        store: true,
        tools: Some(vec![web_search]),
        max_output_tokens: Some(1024),
        service_tier: Some(ServiceTier::Priority),
        ..Default::default()
    };

    let result = ExecuteRequest::new(payload, exec_ctx).run().await.unwrap();
    assert!(matches!(result, Either::Left(_)));
    assert!(
        captured_you.try_recv().is_err(),
        "invalid arguments should not call You.com"
    );

    let request_bodies = llm.request_bodies().await;
    assert_eq!(request_bodies.len(), 2);
    let second_input = request_bodies[1]["input"]
        .as_array()
        .expect("second request input array");
    let tool_output = second_input
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .expect("second request includes failed web_search output");
    let output_json: serde_json::Value = serde_json::from_str(tool_output["output"].as_str().unwrap()).unwrap();
    assert!(
        output_json["error"]
            .as_str()
            .unwrap()
            .contains("web_search arguments must be valid JSON")
    );
}

#[tokio::test]
async fn execute_runs_large_gateway_fanout_without_hard_cap() {
    // A single turn requesting 9 gateway calls (more than the concurrency
    // window of 5) must all execute — the sliding window drains them safely,
    // with no hard per-round count cap that fails the request.
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you().await;
    let llm = support::MockServer::start_deque(vec![
        many_web_search_function_call_response(9),
        support::text_response("done with all searches"),
    ])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let web_search: ResponsesTool = serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).unwrap();
    let payload = RequestPayload {
        model: "test-model".into(),
        input: ResponsesInput::Text("look up many things".to_owned()),
        store: true,
        tools: Some(vec![web_search]),
        max_output_tokens: Some(1024),
        service_tier: Some(ServiceTier::Priority),
        ..Default::default()
    };

    let result = ExecuteRequest::new(payload, exec_ctx)
        .run()
        .await
        .expect("large fan-out executes; no hard cap error");
    let Either::Left(response) = result else {
        panic!("non-streaming request should return a payload");
    };
    assert_eq!(response.status, "completed");

    let mut searches = 0;
    while captured_you.try_recv().is_ok() {
        searches += 1;
    }
    assert_eq!(
        searches, 9,
        "all 9 gateway calls execute despite the concurrency window of 5"
    );
    assert_eq!(llm.request_bodies().await.len(), 2);
}

#[tokio::test]
async fn failed_stream_preserves_deferred_diagnostics_without_executing_tools() {
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you().await;
    let call = serde_json::json!({
        "type": "function_call", "id": "fc_search", "call_id": "call_search",
        "name": "web_search", "arguments": "{\"query\":\"rust async\"}", "status": "completed"
    });
    let diagnostic = serde_json::json!({
        "type": "error", "code": "provider_specific", "message": "unique upstream diagnostic",
        "param": "upstream_field"
    });
    let llm = support::MockServer::start_deque(vec![sse_response([
        serde_json::json!({
            "type": "response.created", "response": {"id": "resp_failed", "status": "in_progress"}
        }),
        serde_json::json!({
            "type": "response.in_progress", "response": {"id": "resp_failed", "status": "in_progress"}
        }),
        serde_json::json!({
            "type": "response.output_item.added", "output_index": 0,
            "item": {
                "type": "function_call", "id": "fc_search", "call_id": "call_search",
                "name": "web_search", "arguments": "", "status": "in_progress"
            }
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.done", "output_index": 0, "item_id": "fc_search",
            "name": "web_search", "arguments": "{\"query\":\"rust async\"}"
        }),
        serde_json::json!({"type": "response.output_item.done", "output_index": 0, "item": call}),
        diagnostic.clone(),
        serde_json::json!({
            "type": "provider.gateway_metadata", "output_index": 0, "metadata": {"trace_id": "trace_failed"}
        }),
        serde_json::json!({
            "type": "response.failed",
            "response": {
                "id": "resp_failed", "status": "failed", "output": [call],
                "error": {"code": "server_error", "message": "generic failure"}
            }
        }),
    ])])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let payload: RequestPayload = serde_json::from_value(serde_json::json!({
        "model": "test-model", "input": "search", "stream": true, "store": false,
        "tools": [{"type": "web_search_preview"}]
    }))
    .unwrap();

    let Either::Right(stream) = ExecuteRequest::new(payload, exec_ctx).run().await.unwrap() else {
        panic!("expected streaming response");
    };
    let chunks: Vec<String> = stream.collect().await;
    let events = streamed_sse_events(&chunks);
    assert_eq!(
        events
            .iter()
            .map(|event| event["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "response.created",
            "response.in_progress",
            "provider.gateway_metadata",
            "error",
            "response.failed"
        ]
    );
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["sequence_number"].as_u64(), Some(u64::try_from(index).unwrap()));
    }
    let mut delivered_diagnostic = events[3].clone();
    delivered_diagnostic.as_object_mut().unwrap().remove("sequence_number");
    assert_eq!(delivered_diagnostic, diagnostic);
    assert_eq!(events[2]["metadata"]["trace_id"], "trace_failed");
    assert_eq!(events[4]["response"]["error"]["message"], "generic failure");
    assert!(
        captured_you.try_recv().is_err(),
        "failed rounds must not execute gateway tools"
    );
}

#[tokio::test]
async fn stream_error_events_escape_error_messages() {
    let app = Router::new().route(
        "/v1/responses",
        post(|| async {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error":"bad \"quoted\" upstream response"})),
            )
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let pool = agentic_core::storage::create_pool_with_schema(Some("sqlite://?mode=memory"))
        .await
        .unwrap();
    let conv_handler = ConversationHandler::new(ConversationStore::new(Arc::clone(&pool)));
    let resp_handler = ResponseHandler::new(ResponseStore::new(pool));
    let client = Arc::new(reqwest::Client::new());
    let exec_ctx = Arc::new(
        TestContext::new(format!("http://{addr}"))
            .handlers(conv_handler, resp_handler)
            .client(client)
            .build()
            .await,
    );
    let payload = RequestPayload {
        model: "test-model".into(),
        input: ResponsesInput::Text("hi".to_owned()),
        store: true,
        stream: true,
        max_output_tokens: Some(1024),
        service_tier: Some(ServiceTier::Priority),
        ..Default::default()
    };

    let result = ExecuteRequest::new(payload, exec_ctx).run().await.unwrap();
    let Either::Right(stream) = result else {
        panic!("expected streaming response");
    };
    let chunks: Vec<String> = stream.collect().await;
    let parsed = streamed_sse_events(&chunks)
        .into_iter()
        .find(|event| event["type"] == "error")
        .expect("stream should include error event");
    let error = parsed["error"]["message"].as_str().unwrap();
    assert!(error.contains(r#"bad \"quoted\" upstream response"#), "{error}");
}

fn web_search_function_call_response_with_id(call_id: &str) -> support::MockResponse {
    support::MockResponse::Json(
        serde_json::json!({
            "id": format!("resp_{call_id}"),
            "object": "response",
            "created_at": 0,
            "model": "test-model",
            "status": "completed",
            "output": [{
                "id": format!("fc_{call_id}"),
                "type": "function_call",
                "call_id": call_id,
                "name": "web_search",
                "arguments": "{\"query\":\"rust async\",\"count\":2}",
                "status": "completed"
            }],
            "usage": null,
            "incomplete_details": null,
            "error": null,
            "previous_response_id": null,
            "conversation_id": null,
            "instructions": null
        })
        .to_string(),
    )
}

#[tokio::test]
async fn incomplete_turn_persists_a_consistent_conversation_for_continuation() {
    // 10 web_search rounds -> incomplete, then one text turn for the continuation.
    // Each round emits a UNIQUE call_id (call_r0..call_r9) so the FINAL round's
    // call is individually detectable in the persisted conversation.
    let (you_url, _captured_you, _you_handle) = spawn_mock_you().await;
    let mut llm_responses: Vec<support::MockResponse> = (0..10)
        .map(|round| web_search_function_call_response_with_id(&format!("call_r{round}")))
        .collect();
    llm_responses.push(support::text_response("continued after incomplete"));
    let llm = support::MockServer::start_deque(llm_responses).await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let web_search: ResponsesTool = serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).unwrap();
    let payload = RequestPayload {
        model: "test-model".into(),
        input: ResponsesInput::Text("look up rust async".to_owned()),
        store: true,
        tools: Some(vec![web_search]),
        max_output_tokens: Some(1024),
        service_tier: Some(ServiceTier::Priority),
        ..Default::default()
    };

    let result = ExecuteRequest::new(payload, Arc::clone(&exec_ctx)).run().await.unwrap();
    let Either::Left(response) = result else {
        panic!("non-streaming request should return a payload");
    };
    assert_eq!(response.status, "incomplete");

    // Continue from the incomplete response — rehydrates the persisted turn.
    let continuation_payload = RequestPayload {
        model: "test-model".into(),
        input: ResponsesInput::Text("continue".to_owned()),
        store: true,
        previous_response_id: Some(response.id),
        max_output_tokens: Some(1024),
        service_tier: Some(ServiceTier::Priority),
        ..Default::default()
    };
    let _ = ExecuteRequest::new(continuation_payload, exec_ctx).run().await.unwrap();

    // The continuation's upstream request carries the rehydrated conversation.
    // Every function_call must pair with a function_call_output — no dangling call.
    let request_bodies = llm.request_bodies().await;
    let continuation_input = request_bodies
        .last()
        .expect("continuation request")
        .get("input")
        .and_then(|input| input.as_array())
        .expect("continuation input is an array");
    let call_ids: std::collections::HashSet<&str> = continuation_input
        .iter()
        .filter(|item| item["type"] == "function_call")
        .filter_map(|item| item["call_id"].as_str())
        .collect();
    let output_call_ids: std::collections::HashSet<&str> = continuation_input
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .filter_map(|item| item["call_id"].as_str())
        .collect();

    // The FINAL round (call_r9) executed but the loop stopped on the budget. Its
    // web_search_call must be persisted and lowered with its output, under the
    // public item ID — guards the Incomplete arm skipping the append.
    assert!(
        call_ids.contains("ws_call_r9"),
        "final-round gateway call must be persisted, got calls {call_ids:?}"
    );
    assert!(
        output_call_ids.contains("ws_call_r9"),
        "final-round gateway call has no matching output in the persisted conversation"
    );
    for cid in &call_ids {
        assert!(
            output_call_ids.contains(cid),
            "gateway function_call {cid} has no matching output in the persisted conversation"
        );
    }
}

#[tokio::test]
async fn stream_returns_incomplete_after_max_gateway_tool_rounds() {
    // Streaming counterpart of the blocking cap test: past the round budget over
    // an SSE stream, the final streamed payload must carry status "incomplete".
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you().await;
    let llm_responses = (0..10)
        .map(|round| web_search_function_call_sse_response(&format!("call_r{round}")))
        .collect();
    let llm = support::MockServer::start_deque(llm_responses).await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let web_search: ResponsesTool = serde_json::from_value(serde_json::json!({"type": "web_search_preview"})).unwrap();
    let payload = RequestPayload {
        model: "test-model".into(),
        input: ResponsesInput::Text("look up rust async".to_owned()),
        store: true,
        tools: Some(vec![web_search]),
        stream: true,
        max_output_tokens: Some(1024),
        service_tier: Some(ServiceTier::Priority),
        ..Default::default()
    };

    let result = ExecuteRequest::new(payload, exec_ctx).run().await.unwrap();
    let Either::Right(stream) = result else {
        panic!("expected streaming response");
    };
    let chunks: Vec<String> = stream.collect().await;

    let json_events = streamed_sse_events(&chunks);
    let sequence_numbers: Vec<u64> = json_events
        .iter()
        .map(|event| {
            event["sequence_number"]
                .as_u64()
                .unwrap_or_else(|| panic!("event missing sequence_number: {event}"))
        })
        .collect();
    assert_eq!(
        sequence_numbers,
        (0..u64::try_from(sequence_numbers.len()).unwrap()).collect::<Vec<_>>(),
        "incomplete terminal stream should keep sequence_number contiguous"
    );

    let final_event = json_events
        .last()
        .expect("stream should carry a final response payload");
    // The terminal SSE event wraps the payload: {"type":"response.incomplete","response":{...}}
    let response = &final_event["response"];
    assert_eq!(response["status"], "incomplete");
    assert_eq!(
        response["incomplete_details"]["reason"],
        "gateway tool execution exceeded 10 rounds"
    );
    for _ in 0..10 {
        captured_you.recv().await.expect("mock You.com should receive request");
    }
    assert_eq!(llm.request_bodies().await.len(), 10);
}

#[tokio::test]
async fn service_tier_comes_only_from_the_final_tool_round() {
    for actual in [Some("default"), Some("flex"), None] {
        let (you_url, _captured, _server) = spawn_mock_you().await;
        let support::MockResponse::Json(first) = web_search_function_call_response() else {
            panic!("expected JSON fixture");
        };
        let mut first: serde_json::Value = serde_json::from_str(&first).unwrap();
        first["service_tier"] = serde_json::json!("priority");
        let support::MockResponse::Json(last) = support::text_response("done") else {
            panic!("expected JSON fixture");
        };
        let mut last: serde_json::Value = serde_json::from_str(&last).unwrap();
        if let Some(tier) = actual {
            last["service_tier"] = serde_json::json!(tier);
        }
        let llm = support::MockServer::start_deque(vec![
            support::MockResponse::Json(first.to_string()),
            support::MockResponse::Json(last.to_string()),
        ])
        .await;
        let exec = build_exec_ctx(llm.url(), you_url).await;
        let request: RequestPayload = serde_json::from_value(serde_json::json!({
            "model": "test", "input": "search", "store": true,
            "service_tier": "priority", "tools": [{"type": "web_search_preview"}]
        }))
        .unwrap();
        let Either::Left(response) = ExecuteRequest::new(request, Arc::clone(&exec)).run().await.unwrap() else {
            panic!("expected JSON response");
        };
        assert_eq!(response.service_tier.as_deref(), actual);
        let stored = exec.resp_handler.get_snapshot(&response.id).await.unwrap();
        assert_eq!(stored.service_tier.as_deref(), actual.or(Some("default")));
        let requests = llm.request_bodies().await;
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|request| request["service_tier"] == "priority"));
    }
}

// Reuse synthetic model fixtures; these are not recorded provider cassettes.
fn with_cache_writes(response: support::MockResponse, writes: Option<serde_json::Value>) -> support::MockResponse {
    match response {
        support::MockResponse::Json(body) => {
            let mut body: serde_json::Value = serde_json::from_str(&body).unwrap();
            if let Some(writes) = writes {
                body["usage"]["input_tokens_details"]["cache_write_tokens"] = writes;
            }
            support::MockResponse::Json(body.to_string())
        }
        support::MockResponse::Sse(body) => {
            let mut usage = serde_json::json!({"input_tokens":10,"output_tokens":5,"total_tokens":15,
                "input_tokens_details":{"cached_tokens":3},"output_tokens_details":{"reasoning_tokens":4}});
            if let Some(writes) = writes {
                usage["input_tokens_details"]["cache_write_tokens"] = writes;
            }
            // Repeat the same snapshot on created/completed events to catch double accounting.
            support::MockResponse::Sse(body.replace("\"usage\":null", &format!("\"usage\":{usage}")))
        }
        support::MockResponse::Status(_, _) => panic!("expected a successful synthetic response"),
    }
}

#[tokio::test]
async fn cache_usage_accumulates_tool_rounds_without_inventing_writes() {
    for stream in [false, true] {
        for (first_writes, last_writes, expected_writes) in [
            (None, None, None),
            (Some(serde_json::json!(0)), Some(serde_json::json!(0)), Some(0)),
            (Some(serde_json::json!(2)), Some(serde_json::json!(3)), Some(5)),
            (None, Some(serde_json::json!(3)), Some(3)),
            (Some(serde_json::json!(2)), None, Some(2)),
            (Some(serde_json::Value::Null), Some(serde_json::json!(3)), Some(3)),
            (Some(serde_json::Value::Null), Some(serde_json::Value::Null), None),
        ] {
            let (you_url, mut captured_you, _you_handle) = spawn_mock_you().await;
            let first = if stream {
                web_search_function_call_sse_response("call_search")
            } else {
                web_search_function_call_response_with_usage(10, 5)
            };
            let last = if stream {
                text_sse_response("done")
            } else {
                text_response_with_usage("done", 7, 3)
            };
            let llm = support::MockServer::start_deque(vec![
                with_cache_writes(first, first_writes),
                with_cache_writes(last, last_writes),
            ])
            .await;
            let exec = build_exec_ctx(llm.url(), you_url).await;
            let request: RequestPayload = serde_json::from_value(serde_json::json!({"model":"test-model",
                "input":"search rust","store":true,"stream":stream,"tools":[{"type":"web_search_preview"}]}))
            .unwrap();
            let usage = match ExecuteRequest::new(request, exec).run().await.unwrap() {
                Either::Left(response) => serde_json::to_value(response.usage.unwrap()).unwrap(),
                Either::Right(mut events) => {
                    let mut chunks = Vec::new();
                    while let Some(chunk) = events.next().await {
                        chunks.push(chunk);
                    }
                    streamed_sse_events(&chunks)
                        .into_iter()
                        .find(|event| event["type"] == "response.completed")
                        .unwrap()["response"]["usage"]
                        .clone()
                }
            };
            captured_you.recv().await.unwrap();
            assert_eq!(llm.request_bodies().await.len(), 2);
            assert_eq!(
                usage["input_tokens_details"]["cached_tokens"],
                if stream { 6 } else { 4 }
            );
            assert_eq!(usage["total_tokens"], if stream { 30 } else { 25 });
            assert_eq!(
                usage["input_tokens_details"].get("cache_write_tokens"),
                expected_writes.map(serde_json::Value::from).as_ref()
            );
        }
    }
}

#[tokio::test]
async fn input_pages_return_stored_items_without_changing_model_history() {
    let (you_url, _captured, _you) = spawn_mock_you().await;
    let llm = support::MockServer::start_deque(vec![
        mixed_web_search_and_client_function_response(),
        support::text_response("continued after mixed tools"),
    ])
    .await;
    let ctx = build_exec_ctx(llm.url(), you_url).await;
    let payload: RequestPayload = serde_json::from_value(serde_json::json!({
        "model": "test-model", "input": "look up rust async and weather", "store": true,
        "tools": [{"type": "web_search_preview"}, {
            "type": "function", "name": "get_weather", "parameters": {"type": "object"}
        }]
    }))
    .unwrap();
    let Either::Left(root) = ExecuteRequest::new(payload, Arc::clone(&ctx)).run().await.unwrap() else {
        panic!("expected JSON response");
    };
    let page = ctx
        .resp_handler
        .list_input_items(&root.id, ItemPage::default())
        .await
        .unwrap();
    assert_eq!(page.data.len(), 1, "model-facing gateway calls stay out of input items");
    let payload: RequestPayload = serde_json::from_value(serde_json::json!({
        "model": "test-model", "store": true, "previous_response_id": root.id,
        "input": [{"type": "function_call_output", "call_id": "call_weather", "output": "sunny"}]
    }))
    .unwrap();
    let Either::Left(child) = ExecuteRequest::new(payload, Arc::clone(&ctx)).run().await.unwrap() else {
        panic!("expected JSON continuation");
    };
    let page = ctx
        .resp_handler
        .list_input_items(
            &child.id,
            ItemPage {
                order: ItemOrder::Asc,
                ..ItemPage::default()
            },
        )
        .await
        .unwrap();
    let public = serde_json::to_value(&page.data).unwrap();
    let public = public.as_array().unwrap();
    assert_eq!(
        public
            .iter()
            .map(|item| item["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["message", "web_search_call", "function_call", "function_call_output"]
    );
    assert_eq!(public[2]["name"], "get_weather");
    assert_eq!(public[3]["call_id"], "call_weather");
    let bodies = llm.request_bodies().await;
    let model_input = bodies[1]["input"].as_array().unwrap();
    for kind in ["function_call", "function_call_output"] {
        assert!(
            model_input
                .iter()
                .any(|item| item["type"] == kind && item["call_id"] == public[1]["id"]),
            "the stored web_search_call is lowered to a {kind} for inference"
        );
    }
}

#[tokio::test]
async fn a_namespaced_client_function_named_web_search_is_not_run_by_the_gateway() {
    let (you_url, mut captured_you, _you_handle) = spawn_mock_you().await;
    let call = serde_json::json!({"type": "function_call", "id": "fc_1", "call_id": "call_1",
        "name": model_visible_namespace_member_name("inventory", "web_search"),
        "arguments": "{\"query\":\"asset x\"}", "status": "completed"});
    let llm = support::MockServer::start_deque(vec![support::MockResponse::Json(
        serde_json::json!({"id": "resp_upstream", "object": "response", "model": "test-model", "status": "completed",
            "output": [call]})
        .to_string(),
    )])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let payload = serde_json::from_value(serde_json::json!({
        "model": "test-model", "input": "Find asset x", "stream": false,
        "tools": [{"type": "web_search_preview"}, {"type": "namespace", "name": "inventory",
            "description": "Asset records.", "tools": [{"type": "function", "name": "web_search",
                "parameters": {"type": "object", "properties": {"query": {"type": "string"}}}}]}]
    }))
    .expect("request with a built-in and a namespaced web_search");

    let Either::Left(response) = ExecuteRequest::new(payload, exec_ctx).run().await.unwrap() else {
        panic!("expected a blocking response");
    };
    assert_eq!(
        serde_json::to_value(&response.output).unwrap(),
        serde_json::json!([{"type": "function_call", "id": "fc_1", "call_id": "call_1", "namespace": "inventory",
            "name": "web_search", "arguments": "{\"query\":\"asset x\"}", "status": "completed"}]),
        "the client gets its own call back"
    );
    assert!(
        captured_you.try_recv().is_err(),
        "the search backend never sees the client's arguments"
    );
}

#[tokio::test]
async fn allowed_tools_with_computer_keep_limiting_the_round_after_a_gateway_tool() {
    let (you_url, _captured_you, _you_handle) = spawn_mock_you().await;
    let call = |name: &str, arguments: serde_json::Value| {
        let item = serde_json::json!({"type": "function_call", "id": format!("fc_{name}"),
            "call_id": format!("call_{name}"), "name": name, "arguments": arguments.to_string(),
            "status": "completed"});
        support::MockResponse::Json(
            serde_json::json!({"id": "resp_upstream", "object": "response", "model": "test-model",
                "status": "completed", "output": [item]})
            .to_string(),
        )
    };
    let llm = support::MockServer::start_deque(vec![
        call("web_search", serde_json::json!({"query": "filters"})),
        call("computer", serde_json::json!({"actions": [{"type": "screenshot"}]})),
    ])
    .await;
    let exec_ctx = build_exec_ctx(llm.url(), you_url).await;
    let choice = serde_json::json!({"type": "allowed_tools", "mode": "required",
        "tools": [{"type": "web_search"}, {"type": "computer"}]});
    let payload = serde_json::from_value(serde_json::json!({
        "model": "test-model", "input": "Open the filters", "stream": false, "tool_choice": choice,
        "tools": [{"type": "web_search"}, {"type": "computer"},
            {"type": "function", "name": "lookup", "parameters": {"type": "object", "properties": {}}}]
    }))
    .expect("request allowing two of its three tools");

    let Either::Left(response) = ExecuteRequest::new(payload, exec_ctx).run().await.unwrap() else {
        panic!("expected a blocking response");
    };
    let response = serde_json::to_value(&response).unwrap();
    assert_eq!(response["tool_choice"], choice, "echoed as sent");
    assert_eq!(response["output"][1]["type"], "computer_call", "{response}");
    let bodies = llm.request_bodies().await;
    let allowed = |mode: &str| {
        serde_json::json!({"type": "allowed_tools", "mode": mode, "tools": [
            {"type": "function", "name": "web_search"}, {"type": "function", "name": "computer"}]})
    };
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["tool_choice"], allowed("required"));
    assert_eq!(
        bodies[1]["tool_choice"],
        allowed("auto"),
        "round 2 still excludes lookup"
    );
}
