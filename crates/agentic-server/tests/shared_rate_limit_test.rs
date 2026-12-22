//! The `database` rate-limit backend: gateways on one persistence database
//! enforce one limit per caller. Runs against SQLite by default, or real
//! Postgres with `TEST_POSTGRES_URL`.
//!
//! Each test uses a rate of one request per minute, so a bucket cannot refill
//! while the test runs and every admit or reject is deterministic.

#[allow(dead_code)]
mod common;
#[path = "common/messages_database.rs"]
mod messages_database;

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use agentic_core::executor::ExecutionContext;
use agentic_server::app::{ServerConfig, build_router_with_auth};
use agentic_server::rate_limit::{RateLimitConfig, RateLimitFailureMode};
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tower::ServiceExt as _;

use common::{test_config, test_state};

/// An upstream that answers every request with an empty JSON object and
/// counts how many requests reached it.
async fn counting_upstream() -> (String, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let app = Router::new().fallback(move || {
        let counter = Arc::clone(&counter);
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            axum::Json(json!({"object": "list", "data": []}))
        }
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, calls)
}

/// One request per minute, with `burst` allowed at once.
fn per_minute(burst: u32) -> RateLimitConfig {
    RateLimitConfig::new(NonZeroU32::MIN, NonZeroU32::new(burst)).unwrap()
}

/// One gateway instance: its own execution context and, with a database, its
/// own connection pool on it.
struct Gateway {
    router: Router,
    context: Arc<ExecutionContext>,
}

impl Gateway {
    async fn new(upstream_url: &str, database_url: Option<&str>, rate_limit: RateLimitConfig) -> Self {
        let mut config = test_config(upstream_url);
        let mut state = test_state(&config).await;
        if let Some(database_url) = database_url {
            config.db_url = Some(database_url.to_owned());
            state.exec_ctx = Arc::new(ExecutionContext::from_config(&config).await.unwrap());
        }
        let context = Arc::clone(&state.exec_ctx);
        let router = build_router_with_auth(
            state,
            &ServerConfig {
                rate_limit: Some(rate_limit),
                ..ServerConfig::from_env()
            },
            None,
        );
        Self { router, context }
    }

    /// Serve the gateway; requests carry their connection's peer address, as in production.
    async fn serve(&self) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let service = self.router.clone().into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
        url
    }

    /// `GET /v1/models` from `peer`, through the router directly.
    async fn models_from(&self, peer: &str) -> axum::response::Response {
        let request = Request::builder()
            .uri("/v1/models")
            .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
            .body(Body::empty())
            .unwrap();
        self.router.clone().oneshot(request).await.unwrap()
    }

    /// `GET /v1/models` from `peer`: its status and how long the gateway took.
    async fn timed_models_from(&self, peer: &str) -> (StatusCode, Duration) {
        let started = Instant::now();
        let status = self.models_from(peer).await.status();
        (status, started.elapsed())
    }

    /// `POST /v1/messages` from `peer`, through the router directly.
    async fn message_from(&self, peer: &str) -> axum::response::Response {
        let body = json!({"model": "m", "max_tokens": 8, "messages": [{"role": "user", "content": "hi"}]});
        let request = Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("content-type", "application/json")
            .header("x-api-key", "anthropic-caller")
            .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
            .body(Body::from(body.to_string()))
            .unwrap();
        self.router.clone().oneshot(request).await.unwrap()
    }
}

/// Two gateway instances on one fresh database.
async fn two_gateways(
    upstream_url: &str,
    rate_limit: RateLimitConfig,
) -> (Gateway, Gateway, Option<tempfile::TempDir>) {
    let (database_url, directory) = messages_database::database().await;
    let first = Gateway::new(upstream_url, Some(&database_url), rate_limit).await;
    let second = Gateway::new(upstream_url, Some(&database_url), rate_limit).await;
    (first, second, directory)
}

fn database(rate_limit: RateLimitConfig) -> RateLimitConfig {
    rate_limit.with_database(RateLimitFailureMode::FailOpen)
}

/// The `retry-after` a fail-closed rejection carries, unlike a full bucket at one request per minute.
const FAIL_CLOSED_RETRY_AFTER: &str = "1";
/// How long a charge waits for the database before its failure mode decides.
const STORE_TIMEOUT: Duration = Duration::from_secs(1);

#[tokio::test]
async fn gateways_on_one_database_enforce_one_limit_per_caller() {
    let (upstream, calls) = counting_upstream().await;
    let (first, second, _database) = two_gateways(&upstream, database(per_minute(2))).await;

    assert_eq!(first.models_from("192.0.2.7:4000").await.status(), StatusCode::OK);
    assert_eq!(second.models_from("192.0.2.7:4001").await.status(), StatusCode::OK);
    for gateway in [&first, &second] {
        assert_eq!(
            gateway.models_from("192.0.2.7:4002").await.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "the caller used its burst across both gateways"
        );
    }
    assert_eq!(
        second.models_from("192.0.2.8:4000").await.status(),
        StatusCode::OK,
        "another caller has its own bucket"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

/// The parts of a limited response that do not depend on timing: its status,
/// header names, request-count headers, whole-second wait, and body.
async fn limited_shape(response: axum::response::Response) -> (StatusCode, BTreeSet<String>, Vec<String>, Value) {
    let status = response.status();
    let headers = response.headers();
    let names = headers
        .keys()
        .map(|name| name.as_str().to_owned())
        .filter(|name| name != "date")
        .collect();
    let values = [
        "retry-after",
        "x-ratelimit-limit-requests",
        "x-ratelimit-remaining-requests",
    ]
    .map(|name| headers[name].to_str().unwrap().to_owned())
    .into();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let mut body: Value = serde_json::from_slice(&bytes).unwrap();
    if let Some(request_id) = body.get_mut("request_id") {
        assert!(request_id.as_str().unwrap().starts_with("req_"));
        *request_id = json!("req_");
    }
    (status, names, values, body)
}

#[tokio::test]
async fn limited_responses_match_the_memory_backend_in_both_formats() {
    let (upstream, _calls) = counting_upstream().await;
    let memory = Gateway::new(&upstream, None, per_minute(1)).await;
    let (database_url, _directory) = messages_database::database().await;
    let shared = Gateway::new(&upstream, Some(&database_url), database(per_minute(1))).await;

    for gateway in [&memory, &shared] {
        assert_eq!(gateway.models_from("192.0.2.7:4000").await.status(), StatusCode::OK);
        assert_ne!(
            gateway.message_from("192.0.2.8:4000").await.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }
    let openai = limited_shape(memory.models_from("192.0.2.7:4000").await).await;
    assert_eq!(openai.0, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(limited_shape(shared.models_from("192.0.2.7:4000").await).await, openai);
    let anthropic = limited_shape(memory.message_from("192.0.2.8:4000").await).await;
    assert_eq!(anthropic.0, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(anthropic.3["error"]["type"], "rate_limit_error");
    assert_eq!(
        limited_shape(shared.message_from("192.0.2.8:4000").await).await,
        anthropic
    );
}

#[tokio::test]
async fn the_failure_mode_decides_while_the_database_is_down() {
    let (upstream, calls) = counting_upstream().await;
    let (database_url, _directory) = messages_database::database().await;
    let open = Gateway::new(
        &upstream,
        Some(&database_url),
        per_minute(1).with_database(RateLimitFailureMode::FailOpen),
    )
    .await;
    let closed = Gateway::new(
        &upstream,
        Some(&database_url),
        per_minute(1).with_database(RateLimitFailureMode::FailClosed),
    )
    .await;
    for gateway in [&open, &closed] {
        gateway.context.storage_pool().unwrap().close().await;
    }

    for peer in ["192.0.2.7:4000", "192.0.2.7:4001", "192.0.2.7:4002"] {
        assert_eq!(
            open.models_from(peer).await.status(),
            StatusCode::OK,
            "fail_open admits past the burst"
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    let rejected = closed.models_from("192.0.2.8:4000").await;
    assert_eq!(rejected.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(rejected.headers()["retry-after"], FAIL_CLOSED_RETRY_AFTER);
    assert_eq!(rejected.headers()["retry-after-ms"], "1000");
    let (_, _, _, body) = limited_shape(rejected).await;
    assert_eq!(
        body,
        json!({"error": {
            "message": "rate limit exceeded; retry after 1 seconds",
            "type": "rate_limit_error",
            "param": null,
            "code": "rate_limit_exceeded"
        }})
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "fail_closed rejected before the upstream"
    );
}

/// Hold a lock every charge waits on until the returned transaction ends. The gateway's own SQLite busy timeout
/// and PostgreSQL lock timeout are longer than its one-second wait, so a charge times out rather than failing at
/// once.
async fn hang_charges(database_url: &str) -> sqlx::Transaction<'static, sqlx::Any> {
    let holder = agentic_core::storage::create_pool(Some(database_url)).await.unwrap();
    let mut lock = holder.as_ref().begin().await.unwrap();
    let statement = if database_url.starts_with("sqlite") {
        "INSERT INTO rate_limit_buckets (caller_key, arrival_at_us) VALUES ('held', 0)"
    } else {
        "LOCK TABLE rate_limit_buckets IN ACCESS EXCLUSIVE MODE"
    };
    sqlx::query(statement).execute(&mut *lock).await.unwrap();
    lock
}

#[tokio::test]
async fn a_hung_database_keeps_at_most_one_request_waiting_on_it() {
    let (upstream, calls) = counting_upstream().await;
    let (database_url, _directory) = messages_database::database().await;
    let rate_limit = per_minute(3).with_database(RateLimitFailureMode::FailClosed);
    let gateway = Gateway::new(&upstream, Some(&database_url), rate_limit).await;
    let lock = hang_charges(&database_url).await;

    let (status, waited) = gateway.timed_models_from("192.0.2.7:4000").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(waited >= STORE_TIMEOUT, "the first charge waited for the database");
    let (status, waited) = gateway.timed_models_from("192.0.2.8:4000").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        waited < STORE_TIMEOUT / 2,
        "for a second, charges do not ask the database"
    );

    tokio::time::sleep(STORE_TIMEOUT + Duration::from_millis(100)).await;
    let (first, second) = tokio::join!(
        gateway.timed_models_from("192.0.2.8:4000"),
        gateway.timed_models_from("192.0.2.9:4000")
    );
    assert_eq!(
        (first.0, second.0),
        (StatusCode::TOO_MANY_REQUESTS, StatusCode::TOO_MANY_REQUESTS)
    );
    let waiting = [first.1, second.1]
        .into_iter()
        .filter(|waited| *waited >= STORE_TIMEOUT)
        .count();
    assert_eq!(waiting, 1, "one request asked whether the database recovered");

    lock.rollback().await.unwrap();
    tokio::time::sleep(STORE_TIMEOUT + Duration::from_millis(100)).await;
    assert_eq!(gateway.models_from("192.0.2.8:4000").await.status(), StatusCode::OK);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn fail_open_charges_the_instance_bucket_while_it_does_not_ask_a_hung_database() {
    let (upstream, calls) = counting_upstream().await;
    let (database_url, _directory) = messages_database::database().await;
    let gateway = Gateway::new(&upstream, Some(&database_url), database(per_minute(2))).await;
    assert_eq!(gateway.models_from("192.0.2.7:4000").await.status(), StatusCode::OK);
    let lock = hang_charges(&database_url).await;

    let (status, waited) = gateway.timed_models_from("192.0.2.7:4000").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a request the database did not answer is admitted"
    );
    assert!(waited >= STORE_TIMEOUT, "the charge waited for the database");
    // That request was not charged; the instance's bucket continues from the one the database did charge.
    let (status, waited) = gateway.timed_models_from("192.0.2.7:4000").await;
    assert_eq!(status, StatusCode::OK);
    assert!(waited < STORE_TIMEOUT / 2, "the gateway did not ask the database");
    assert_eq!(
        gateway.models_from("192.0.2.7:4000").await.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "the caller used its burst of two"
    );
    assert_eq!(
        gateway.models_from("192.0.2.8:4000").await.status(),
        StatusCode::OK,
        "another caller has its own bucket"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    lock.rollback().await.unwrap();
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn recv(socket: &mut Socket) -> Value {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("timed out waiting for a websocket message")
            .expect("websocket closed")
            .expect("websocket error");
        if let Message::Text(text) = message {
            return serde_json::from_str(&text).unwrap();
        }
    }
}

/// A response the gateway completes locally, without calling the upstream.
fn local_create() -> Message {
    let create = json!({"type": "response.create", "model": "test-model", "input": [], "generate": false, "store": false, "stream": true});
    Message::Text(create.to_string().into())
}

#[tokio::test]
async fn websocket_upgrades_and_creates_are_charged_to_the_shared_bucket() {
    let (upstream, _calls) = counting_upstream().await;
    let (first, second, _database) = two_gateways(&upstream, database(per_minute(3))).await;
    let (first_url, second_url) = (first.serve().await, second.serve().await);

    // The upgrade and one create on the first gateway, one request on the second: the burst is used.
    let (mut socket, _) = connect_async(format!("{}/v1/responses", first_url.replacen("http", "ws", 1)))
        .await
        .unwrap();
    socket.send(local_create()).await.unwrap();
    assert_eq!(recv(&mut socket).await["type"], "response.created");
    assert_eq!(recv(&mut socket).await["type"], "response.completed");
    let models = reqwest::get(format!("{second_url}/v1/models")).await.unwrap();
    assert_eq!(models.status(), StatusCode::OK);

    socket.send(local_create()).await.unwrap();
    let error = recv(&mut socket).await;
    assert_eq!(error["type"], "error", "{error}");
    assert_eq!(error["status"], 429, "{error}");
    assert_eq!(error["error"]["code"], "rate_limit_exceeded", "{error}");
}
