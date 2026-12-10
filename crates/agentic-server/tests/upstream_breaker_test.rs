//! The opt-in upstream circuit breaker on the gateway's HTTP routes.
//!
//! Each gateway opens its circuit for a minute, so it cannot close while a
//! test runs. The advertised wait shrinks by however long the test takes; the
//! exact rounding and the state transitions are covered by the breaker's
//! paused-time unit tests.

#[allow(dead_code)]
mod common;

use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::time::Duration;

use agentic_core::config::UpstreamBreakerConfig;
use agentic_core::executor::MessagesResultKey;
use agentic_core::test_support::TestContext;
use agentic_core::tool::WebSearchHandler;
use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::StreamExt as _;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use common::{spawn_gateway, test_config, test_state};

const OPEN: Duration = Duration::from_mins(1);

/// What the upstream answers.
const FAIL: u8 = 0;
const CLIENT_ERROR: u8 = 1;
const BROKEN_STREAM: u8 = 2;

/// An upstream whose answer the test chooses, counting the requests that reach it.
#[derive(Clone)]
struct Upstream {
    url: String,
    calls: Arc<AtomicUsize>,
    mode: Arc<AtomicU8>,
}

impl Upstream {
    async fn spawn(mode: u8) -> Self {
        let calls = Arc::new(AtomicUsize::new(0));
        let mode = Arc::new(AtomicU8::new(mode));
        let (counter, chosen) = (Arc::clone(&calls), Arc::clone(&mode));
        let app = Router::new().fallback(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            let mode = chosen.load(Ordering::SeqCst);
            async move { answer(mode) }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, calls, mode }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn answer_with(&self, mode: u8) {
        self.mode.store(mode, Ordering::SeqCst);
    }
}

fn answer(mode: u8) -> Response {
    match mode {
        FAIL => (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({"error": {"message": "engine overloaded", "type": "server_error"}})),
        )
            .into_response(),
        CLIENT_ERROR => (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": {"message": "bad request", "type": "invalid_request_error"}})),
        )
            .into_response(),
        _ => {
            // The headers and first frame are flushed before the body fails.
            let first =
                futures::stream::once(async { Ok(Bytes::from_static(b"event: ping\ndata: {\"type\": \"ping\"}\n\n")) });
            let crash = futures::stream::once(async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Err(std::io::Error::other("engine crashed mid-stream"))
            });
            let frames = first.chain(crash);
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(frames))
                .unwrap()
        }
    }
}

fn breaker(threshold: Option<u32>) -> UpstreamBreakerConfig {
    UpstreamBreakerConfig {
        failure_threshold: threshold.and_then(NonZeroU32::new),
        open_duration: OPEN,
        ..UpstreamBreakerConfig::default()
    }
}

/// A gateway whose executor and proxy share one breaker, as `build_state` wires them.
async fn gateway(upstream: &Upstream, threshold: Option<u32>) -> String {
    let mut config = test_config(&upstream.url);
    config.responses.upstream_breaker = breaker(threshold);
    let mut state = test_state(&config).await;
    state.proxy_state = state
        .proxy_state
        .with_upstream_breaker(state.exec_ctx.upstream_breaker().clone());
    spawn_gateway(state).await.0
}

/// A gateway that runs `web_search` itself, so Messages requests declaring it
/// take the gateway tool loop instead of the proxy.
async fn messages_loop_gateway(upstream: &Upstream, threshold: u32) -> String {
    let mut config = test_config(&upstream.url);
    config.responses.upstream_breaker = breaker(Some(threshold));
    let mut state = test_state(&config).await;
    let client = Arc::new(reqwest::Client::new());
    let exec_ctx = TestContext::new(upstream.url.clone())
        .client(Arc::clone(&client))
        .responses_config(config.responses)
        .gateway_executor(Arc::new(WebSearchHandler::with_api_key(
            client,
            "local-key".to_owned(),
            &upstream.url,
        )))
        .messages_result_key(MessagesResultKey::from_secret(b"an operator secret of thirty-two+ bytes").unwrap())
        .build()
        .await;
    state.exec_ctx = Arc::new(exec_ctx);
    spawn_gateway(state).await.0
}

async fn post(url: &str, path: &str, body: &Value) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{url}{path}"))
        .json(body)
        .send()
        .await
        .unwrap()
}

fn responses_request(stream: bool) -> Value {
    json!({"model": "test-model", "input": "hi", "store": false, "stream": stream})
}

fn messages_request(stream: bool) -> Value {
    json!({
        "model": "test-model",
        "max_tokens": 16,
        "stream": stream,
        "messages": [{"role": "user", "content": "hi"}],
    })
}

fn chat_request() -> Value {
    json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}]})
}

fn header<'a>(response: &'a reqwest::Response, name: &str) -> &'a str {
    response.headers()[name].to_str().unwrap()
}

/// Checks a rejection's status and retry headers and returns its JSON body.
async fn rejection(response: reqwest::Response) -> Value {
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(header(&response, "content-type").starts_with("application/json"));
    let seconds: u64 = header(&response, "retry-after").parse().unwrap();
    let millis: u64 = header(&response, "retry-after-ms").parse().unwrap();
    assert!(
        (OPEN.as_secs() - 5..=OPEN.as_secs()).contains(&seconds),
        "retry-after {seconds}"
    );
    assert!(millis <= 60_000, "retry-after-ms {millis}");
    assert_eq!(seconds, millis.div_ceil(1000), "both hints round up the same wait");
    let body: Value = response.json().await.unwrap();
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("the upstream circuit is open and the request was not sent; retry after"),
        "{message}"
    );
    body
}

async fn assert_forwarded_failure(response: reqwest::Response) {
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["message"], "engine overloaded", "{body}");
}

#[tokio::test]
async fn responses_fail_fast_with_the_openai_envelope_once_the_circuit_opens() {
    let upstream = Upstream::spawn(FAIL).await;
    let url = gateway(&upstream, Some(2)).await;
    assert_forwarded_failure(post(&url, "/v1/responses", &responses_request(false)).await).await;
    assert_forwarded_failure(post(&url, "/v1/responses", &responses_request(true)).await).await;
    assert_eq!(upstream.calls(), 2);

    for stream in [false, true] {
        let body = rejection(post(&url, "/v1/responses", &responses_request(stream)).await).await;
        assert_eq!(body["error"]["type"], "upstream_error", "{body}");
        assert_eq!(body["error"]["code"], "upstream_circuit_open", "{body}");
    }
    assert_eq!(
        upstream.calls(),
        2,
        "the upstream is not contacted while the circuit is open"
    );
}

#[tokio::test]
async fn forwarded_routes_share_the_circuit_and_answer_in_their_own_envelope() {
    let upstream = Upstream::spawn(FAIL).await;
    let url = gateway(&upstream, Some(2)).await;
    assert_forwarded_failure(post(&url, "/v1/messages", &messages_request(false)).await).await;
    assert_forwarded_failure(post(&url, "/v1/chat/completions", &chat_request()).await).await;
    assert_eq!(upstream.calls(), 2);

    for stream in [false, true] {
        let body = rejection(post(&url, "/v1/messages", &messages_request(stream)).await).await;
        assert_eq!(body["type"], "error", "{body}");
        assert_eq!(body["error"]["type"], "api_error", "{body}");
    }
    let body = rejection(post(&url, "/v1/chat/completions", &chat_request()).await).await;
    assert_eq!(body["error"]["type"], "api_error", "{body}");
    assert_eq!(body["error"]["code"], "upstream_circuit_open", "{body}");
    let body = rejection(post(&url, "/v1/responses", &responses_request(false)).await).await;
    assert_eq!(body["error"]["code"], "upstream_circuit_open", "{body}");
    assert_eq!(
        upstream.calls(),
        2,
        "the upstream is not contacted while the circuit is open"
    );
}

#[tokio::test]
async fn the_messages_tool_loop_fails_fast_with_the_anthropic_envelope() {
    let upstream = Upstream::spawn(FAIL).await;
    let url = messages_loop_gateway(&upstream, 1).await;
    let mut request = messages_request(false);
    request["tools"] = json!([{"type": "web_search_20250305", "name": "web_search"}]);
    assert_forwarded_failure(post(&url, "/v1/messages", &request).await).await;
    assert_eq!(upstream.calls(), 1);

    for stream in [false, true] {
        request["stream"] = json!(stream);
        let body = rejection(post(&url, "/v1/messages", &request).await).await;
        assert_eq!(body["type"], "error", "{body}");
        assert_eq!(body["error"]["type"], "api_error", "{body}");
    }
    assert_eq!(
        upstream.calls(),
        1,
        "the upstream is not contacted while the circuit is open"
    );
}

#[tokio::test]
async fn client_errors_and_malformed_requests_do_not_open_the_circuit() {
    let upstream = Upstream::spawn(CLIENT_ERROR).await;
    let url = gateway(&upstream, Some(1)).await;
    for _ in 0..3 {
        let response = post(&url, "/v1/responses", &responses_request(false)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let response = post(&url, "/v1/messages", &messages_request(false)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(upstream.calls(), 4);

    let malformed = reqwest::Client::new()
        .post(format!("{url}/v1/responses"))
        .header("content-type", "application/json")
        .body("{")
        .send()
        .await
        .unwrap();
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    assert_eq!(upstream.calls(), 4, "a malformed request never reaches the upstream");

    upstream.answer_with(FAIL);
    assert_forwarded_failure(post(&url, "/v1/responses", &responses_request(false)).await).await;
    rejection(post(&url, "/v1/responses", &responses_request(false)).await).await;
    assert_eq!(upstream.calls(), 5);
}

#[tokio::test]
async fn a_stream_that_fails_after_its_headers_does_not_open_the_circuit() {
    let upstream = Upstream::spawn(BROKEN_STREAM).await;
    let url = gateway(&upstream, Some(1)).await;
    for _ in 0..2 {
        let response = post(&url, "/v1/responses", &responses_request(true)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let _ = response.bytes().await;
        let response = post(&url, "/v1/messages", &messages_request(true)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let _ = response.bytes().await;
    }
    assert_eq!(upstream.calls(), 4);

    upstream.answer_with(FAIL);
    assert_forwarded_failure(post(&url, "/v1/responses", &responses_request(false)).await).await;
    assert_eq!(upstream.calls(), 5, "the circuit was still closed");
}

#[tokio::test]
async fn without_a_threshold_every_failure_is_forwarded() {
    let upstream = Upstream::spawn(FAIL).await;
    let url = gateway(&upstream, None).await;
    for _ in 0..5 {
        assert_forwarded_failure(post(&url, "/v1/responses", &responses_request(false)).await).await;
        assert_forwarded_failure(post(&url, "/v1/messages", &messages_request(false)).await).await;
    }
    assert_eq!(upstream.calls(), 10);
}
