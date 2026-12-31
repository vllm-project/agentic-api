use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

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
use crate::tool::mcp::{McpClient, McpError, McpServerEntry};

const HOSTNAME_URL: &str = "http://mcp.test/mcp";

#[derive(Clone, Copy, PartialEq)]
enum FirstRequestFault {
    None,
    InitializeRejected,
    CallResponseLost,
}

#[derive(Default)]
struct McpRequests {
    initialize: AtomicUsize,
    call: AtomicUsize,
}

struct McpFixture {
    address: SocketAddr,
    requests: Arc<McpRequests>,
    server: tokio::task::JoinHandle<()>,
}

impl McpFixture {
    async fn start() -> Self {
        Self::start_faulty(FirstRequestFault::None).await
    }

    async fn start_faulty(fault: FirstRequestFault) -> Self {
        let requests = Arc::new(McpRequests::default());
        let app = Router::new()
            .route("/mcp", post(answer))
            .with_state((Arc::clone(&requests), fault));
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

    fn connection(&self) -> McpServerConnection {
        connection_to(self.url())
    }
}

fn connection_to(url: String) -> McpServerConnection {
    McpServerConnection::configured(
        "fixture".to_owned(),
        McpServerEntry::Http {
            url,
            headers: None,
            allowed_tools: None,
            require_approval: Some("never".to_owned()),
            description: None,
            defer_loading: None,
        },
    )
}

async fn answer(
    State((requests, fault)): State<(Arc<McpRequests>, FirstRequestFault)>,
    Json(request): Json<Value>,
) -> Response {
    // A pooled socket would outlive the stopped listener.
    let close = [(header::CONNECTION, "close")];
    let result = match request["method"].as_str() {
        Some("initialize") => {
            let earlier_requests = requests.initialize.fetch_add(1, Ordering::SeqCst);
            if fault == FirstRequestFault::InitializeRejected && earlier_requests == 0 {
                return (StatusCode::INTERNAL_SERVER_ERROR, close).into_response();
            }
            json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                "serverInfo": {"name": "fixture", "version": "1"}})
        }
        Some("tools/call") => {
            let earlier_calls = requests.call.fetch_add(1, Ordering::SeqCst);
            assert!(
                fault != FirstRequestFault::CallResponseLost || earlier_calls > 0,
                "drops the connection after receiving the call"
            );
            json!({"content": [{"type": "text", "text": "done"}]})
        }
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
    let old = McpFixture::start().await;
    let new = McpFixture::start().await;
    let connection = connection_to(HOSTNAME_URL.to_owned());
    resolving_to(old.address, call(&connection)).await.unwrap();
    let stale = connection.client().await.unwrap();
    let old_requests = old.stop().await;

    let calls = join_all((0..8).map(|_| call(&connection)));
    for result in resolving_to(new.address, calls).await {
        result.unwrap();
    }

    assert_eq!(old_requests.call.load(Ordering::SeqCst), 1);
    assert_eq!(new.requests.initialize.load(Ordering::SeqCst), 1);
    assert_eq!(new.requests.call.load(Ordering::SeqCst), 8);
    assert!(
        stale.is_lost(),
        "calls still queued on the old client must not wait for it"
    );
}

#[tokio::test]
async fn a_call_delivered_before_a_hostname_moves_is_not_sent_to_the_new_address() {
    let old = McpFixture::start_faulty(FirstRequestFault::CallResponseLost).await;
    let new = McpFixture::start().await;
    let connection = connection_to(HOSTNAME_URL.to_owned());
    resolving_to(old.address, connection.client()).await.unwrap();

    resolving_to(new.address, call(&connection))
        .await
        .expect_err("the old server received the call and never answered");
    let old_requests = old.stop().await;
    assert_eq!(old_requests.call.load(Ordering::SeqCst), 1);
    assert_eq!(new.requests.call.load(Ordering::SeqCst), 0);

    resolving_to(new.address, call(&connection)).await.unwrap();
    assert_eq!(new.requests.call.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_call_whose_response_is_lost_is_not_repeated() {
    let fixture = McpFixture::start_faulty(FirstRequestFault::CallResponseLost).await;
    let connection = fixture.connection();

    call(&connection)
        .await
        .expect_err("the server received the call and never answered");
    assert_eq!(fixture.requests.call.load(Ordering::SeqCst), 1);

    call(&connection).await.unwrap();
    assert_eq!(fixture.requests.call.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn requests_on_a_retired_client_are_never_sent() {
    let fixture = McpFixture::start().await;
    let client = McpClient::connect(&fixture.url(), None).await.unwrap();
    client.retire();

    let error = client.call_tool("work", Some(Map::new())).await.unwrap_err();

    assert!(error.is_undelivered(), "{error:?}");
    assert_eq!(fixture.requests.call.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn waiting_calls_share_a_failed_attempt_and_a_later_call_connects_again() {
    let fixture = McpFixture::start_faulty(FirstRequestFault::InitializeRejected).await;
    let connection = fixture.connection();

    for result in join_all((0..8).map(|_| call(&connection))).await {
        result.expect_err("the only attempt failed");
    }
    assert_eq!(fixture.requests.initialize.load(Ordering::SeqCst), 1);

    call(&connection).await.unwrap();
    assert_eq!(fixture.requests.initialize.load(Ordering::SeqCst), 2);
}
