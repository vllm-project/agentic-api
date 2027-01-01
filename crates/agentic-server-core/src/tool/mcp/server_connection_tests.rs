use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use futures::future::join_all;
use rmcp::model::CallToolResult;
use serde_json::{Map, Value, json};

use super::McpServerConnection;
use crate::tool::mcp::client::test_support::resolving_to;
use crate::tool::mcp::{McpClient, McpError};

const HOSTNAME_URL: &str = "http://mcp.test/mcp";

#[derive(Default)]
struct McpRequests {
    received: Mutex<Vec<String>>,
    method_unanswered_once: Option<&'static str>,
}

impl McpRequests {
    fn count(&self, method: &str) -> usize {
        self.received
            .lock()
            .unwrap()
            .iter()
            .filter(|received| *received == method)
            .count()
    }
}

struct McpFixture {
    address: SocketAddr,
    requests: Arc<McpRequests>,
    server: tokio::task::JoinHandle<()>,
}

impl McpFixture {
    async fn start(method_unanswered_once: Option<&'static str>) -> Self {
        let requests = Arc::new(McpRequests {
            method_unanswered_once,
            ..McpRequests::default()
        });
        let app = Router::new()
            .route("/mcp", post(answer))
            .with_state(Arc::clone(&requests));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            address,
            requests,
            server,
        }
    }

    async fn stop(self) -> Arc<McpRequests> {
        self.server.abort();
        self.server.await.unwrap_err();
        self.requests
    }

    fn url(&self) -> String {
        format!("http://{}/mcp", self.address)
    }
}

fn connection_to(url: &str) -> McpServerConnection {
    McpServerConnection::configured(
        "fixture".to_owned(),
        serde_json::from_value(json!({"url": url})).unwrap(),
    )
}

async fn answer(State(requests): State<Arc<McpRequests>>, Json(request): Json<Value>) -> Response {
    let method = request["method"].as_str().unwrap();
    requests.received.lock().unwrap().push(method.to_owned());
    assert!(
        requests.method_unanswered_once != Some(method) || requests.count(method) > 1,
        "drops the connection after receiving the request"
    );
    // A pooled socket would outlive the stopped listener.
    let close = [(header::CONNECTION, "close")];
    let result = match method {
        "initialize" => json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
            "serverInfo": {"name": "fixture", "version": "1"}}),
        "tools/call" => json!({"content": [{"type": "text", "text": "done"}]}),
        _ => return (StatusCode::ACCEPTED, close).into_response(),
    };
    (
        close,
        Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result})),
    )
        .into_response()
}

async fn call(connection: &McpServerConnection) -> Result<CallToolResult, Arc<McpError>> {
    connection
        .run(|client| async move { client.call_tool("work", Some(Map::new())).await })
        .await
}

#[tokio::test]
async fn concurrent_calls_after_a_hostname_moves_share_one_new_connection() {
    let old = McpFixture::start(None).await;
    let new = McpFixture::start(None).await;
    let connection = connection_to(HOSTNAME_URL);
    resolving_to(old.address, call(&connection)).await.unwrap();
    let old_requests = old.stop().await;

    let calls = join_all((0..8).map(|_| call(&connection)));
    for result in resolving_to(new.address, calls).await {
        result.unwrap();
    }

    assert_eq!(old_requests.count("tools/call"), 1);
    assert_eq!(new.requests.count("initialize"), 1);
    assert_eq!(new.requests.count("tools/call"), 8);
}

#[tokio::test]
async fn a_call_delivered_before_a_hostname_moves_is_not_sent_to_the_new_address() {
    let old = McpFixture::start(Some("tools/call")).await;
    let new = McpFixture::start(None).await;
    let connection = connection_to(HOSTNAME_URL);
    resolving_to(old.address, connection.client()).await.unwrap();

    resolving_to(new.address, call(&connection))
        .await
        .expect_err("the old server received the call and never answered");
    let old_requests = old.stop().await;
    assert_eq!(old_requests.count("tools/call"), 1);
    assert_eq!(new.requests.count("tools/call"), 0);

    resolving_to(new.address, call(&connection)).await.unwrap();
    assert_eq!(new.requests.count("tools/call"), 1);
}

#[tokio::test]
async fn requests_on_a_retired_client_are_never_sent() {
    let fixture = McpFixture::start(None).await;
    let client = McpClient::connect(&fixture.url(), None).await.unwrap();
    client.retire();

    let error = client.call_tool("work", Some(Map::new())).await.unwrap_err();

    assert!(error.is_undelivered(), "{error:?}");
    assert_eq!(fixture.requests.count("tools/call"), 0);
}

#[tokio::test]
async fn waiting_calls_share_a_failed_attempt_and_a_later_call_connects_again() {
    let fixture = McpFixture::start(Some("initialize")).await;
    let connection = connection_to(&fixture.url());

    for result in join_all((0..8).map(|_| call(&connection))).await {
        result.expect_err("the only attempt failed");
    }
    assert_eq!(fixture.requests.count("initialize"), 1);

    call(&connection).await.unwrap();
    assert_eq!(fixture.requests.count("initialize"), 2);
}
