//! SSE keep-alive comments on idle event streams.
#[allow(dead_code)]
mod common;

use std::convert::Infallible;
use std::time::Duration;

use agentic_server::app::{ServerConfig, build_router_with_auth};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::response::Response;
use axum::routing::post;
use serde_json::json;
use tokio::net::TcpListener;

use common::{test_config, test_state};

struct Server(tokio::task::JoinHandle<()>);
impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn spawn(app: Router) -> (String, Server) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (
        url,
        Server(tokio::spawn(async move { axum::serve(listener, app).await.unwrap() })),
    )
}

/// A Messages stream that is silent for longer than the keep-alive interval
/// between its first event and its terminal event.
async fn streaming_messages() -> Response {
    let body = Body::from_stream(async_stream::stream! {
        yield Ok::<_, Infallible>(Bytes::from_static(
            b"event: message_start\ndata: {\"type\":\"message_start\"}\n\n",
        ));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        yield Ok(Bytes::from_static(
            b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ));
    });
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(body)
        .unwrap()
}

/// A buffered SSE body with an explicit length, as a proxy can forward one.
async fn buffered_messages() -> Response {
    let body = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    Response::builder()
        .header("content-type", "text/event-stream")
        .header("content-length", body.len())
        .body(Body::from(body))
        .unwrap()
}

async fn gateway(upstream: &str, keep_alive: Option<Duration>) -> (String, Server) {
    let state = test_state(&test_config(upstream)).await;
    let config = ServerConfig {
        sse_keep_alive: keep_alive,
        ..ServerConfig::from_env()
    };
    spawn(build_router_with_auth(state, &config, None)).await
}

async fn messages(gateway: &str) -> String {
    reqwest::Client::new()
        .post(format!("{gateway}/v1/messages"))
        .header("x-api-key", "anthropic-key")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "test-model",
            "max_tokens": 16,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
}

#[tokio::test]
async fn an_idle_messages_stream_receives_keep_alive_comments() {
    let (upstream, _upstream_server) = spawn(Router::new().route("/v1/messages", post(streaming_messages))).await;
    let (gateway, _gateway_server) = gateway(&upstream, Some(Duration::from_millis(100))).await;

    let body = messages(&gateway).await;
    let terminal = body.find("event: message_stop").expect("terminal frame is forwarded");
    assert!(
        body[..terminal].contains(": keep-alive"),
        "the silent gap should carry comments: {body}"
    );
    assert!(
        !body[terminal..].contains(": keep-alive"),
        "no comment follows the terminal frame: {body}"
    );
}

#[tokio::test]
async fn a_buffered_event_stream_loses_its_stale_content_length() {
    let (upstream, _upstream_server) = spawn(Router::new().route("/v1/messages", post(buffered_messages))).await;
    let (gateway, _gateway_server) = gateway(&upstream, Some(Duration::from_secs(30))).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/messages"))
        .header("x-api-key", "anthropic-key")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "test-model",
            "max_tokens": 16,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await
        .unwrap();
    assert!(
        response.headers().get("content-length").is_none(),
        "the wrapped stream is framed by the transport"
    );
    let body = response.text().await.unwrap();
    assert!(body.contains("event: message_stop"), "the body is intact: {body}");
}

#[tokio::test]
async fn keep_alive_comments_can_be_disabled() {
    let (upstream, _upstream_server) = spawn(Router::new().route("/v1/messages", post(streaming_messages))).await;
    let (gateway, _gateway_server) = gateway(&upstream, None).await;

    let body = messages(&gateway).await;
    assert!(
        body.contains("event: message_stop"),
        "the stream still completes: {body}"
    );
    assert!(
        !body.contains(": keep-alive"),
        "disabled keep-alive adds no comments: {body}"
    );
}
