//! `Idempotency-Key` on `POST /v1/responses`: a retry is answered from the
//! stored response, a reused key with another body or a duplicate in flight is
//! rejected before inference, and keys are scoped to the caller.
#[allow(dead_code)]
mod background_support;
#[allow(dead_code)]
mod common;

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use background_support::{Gateway, TestDb, bounded};
use http::{HeaderMap, StatusCode};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify, Semaphore};

const TTL: Duration = Duration::from_secs(3600);

/// One upstream call: its body and whether it carried an `Idempotency-Key`.
type Call = (Value, bool);

/// A model that answers every request, streams when asked, and holds a request whose input text is `"hold"`.
struct Upstream {
    url: String,
    calls: Arc<Mutex<Vec<Call>>>,
    started: Arc<Notify>,
    release: Arc<Semaphore>,
}

fn answer(text: &str) -> Value {
    json!({
        "id": "resp_upstream", "object": "response", "created_at": 1, "model": "test-model",
        "status": "completed",
        "output": [{"type": "message", "id": "msg_answer", "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": text, "annotations": []}]}],
        "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4}
    })
}

fn sse(response: &Value) -> String {
    let events = [
        json!({"type": "response.created", "response": {"id": "resp_upstream", "status": "in_progress"}}),
        json!({"type": "response.output_item.added", "output_index": 0,
            "item": {"type": "message", "id": "msg_answer", "role": "assistant", "status": "in_progress", "content": []}}),
        json!({"type": "response.output_text.delta", "output_index": 0, "item_id": "msg_answer", "content_index": 0,
            "delta": "streamed"}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": response["output"][0]}),
        json!({"type": "response.completed", "response": response}),
    ];
    let mut body = String::new();
    for (sequence, mut event) in events.into_iter().enumerate() {
        event["sequence_number"] = json!(sequence);
        write!(body, "event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()).unwrap();
    }
    body.push_str("data: [DONE]\n\n");
    body
}

impl Upstream {
    async fn start() -> Self {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Semaphore::new(0));
        let (route_calls, route_started, route_release) =
            (Arc::clone(&calls), Arc::clone(&started), Arc::clone(&release));
        let app = Router::new().route(
            "/v1/responses",
            post(move |headers: HeaderMap, body: Bytes| {
                let (calls, started, release) = (
                    Arc::clone(&route_calls),
                    Arc::clone(&route_started),
                    Arc::clone(&route_release),
                );
                async move {
                    let request: Value = serde_json::from_slice(&body).unwrap();
                    calls
                        .lock()
                        .await
                        .push((request.clone(), headers.contains_key("idempotency-key")));
                    started.notify_one();
                    let marked = |text: &[u8]| body.windows(text.len()).any(|window| window == text);
                    let calls_so_far = calls.lock().await.len();
                    if marked(b"\"fail once\"") && calls_so_far == 1 {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            axum::Json(json!({"error": {"message": "upstream failed", "type": "server_error"}})),
                        )
                            .into_response();
                    }
                    // The gateway forwards `input` as message items, so match the text anywhere in the body.
                    if marked(b"\"hold\"") {
                        release.acquire().await.unwrap().forget();
                    }
                    let response = answer("streamed");
                    if request["stream"] == true {
                        return Response::builder()
                            .header("content-type", "text/event-stream")
                            .body(Body::from(sse(&response)))
                            .unwrap();
                    }
                    axum::Json(response).into_response()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            url,
            calls,
            started,
            release,
        }
    }

    async fn count(&self) -> usize {
        self.calls.lock().await.len()
    }
}

async fn gateway(upstream: &Upstream, db: &TestDb, ttl: Option<Duration>) -> Gateway {
    let mut config = Gateway::config(&upstream.url, db);
    config.responses.idempotency_key_ttl = ttl;
    Gateway::start(&config).await
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or_else(|_| panic!("JSON body: {}", self.text))
    }
}

async fn create(gateway: &Gateway, key: Option<&str>, bearer: &str, body: &Value) -> Reply {
    let mut request = gateway
        .client
        .post(format!("{}/v1/responses", gateway.url))
        .bearer_auth(bearer)
        .json(body);
    if let Some(key) = key {
        request = request.header("Idempotency-Key", key);
    }
    let response = bounded("a gateway response", request.send()).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let text = bounded("a gateway body", response.text()).await.unwrap();
    Reply { status, headers, text }
}

fn request(input: &str) -> Value {
    json!({"model": "test-model", "input": input})
}

#[tokio::test]
async fn keyed_retry_replays_the_stored_response_without_a_second_inference() {
    let upstream = Upstream::start().await;
    let db = TestDb::new().await;
    let gateway = gateway(&upstream, &db, Some(TTL)).await;

    let first = create(&gateway, Some("k1"), "test-key", &request("hi")).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    let retry = create(&gateway, Some("k1"), "test-key", &request("hi")).await;
    assert_eq!(retry.status, StatusCode::OK, "{}", retry.text);
    assert_eq!(retry.json(), first.json(), "the replay is the original response");
    assert_eq!(upstream.count().await, 1);
    assert!(
        !upstream.calls.lock().await[0].1,
        "the gateway owns the key and does not forward it"
    );

    let reused = create(&gateway, Some("k1"), "test-key", &request("other")).await;
    assert_eq!(reused.status, StatusCode::CONFLICT, "{}", reused.text);
    assert_eq!(reused.json()["error"]["code"], "idempotency_key_reuse");
    assert_eq!(reused.json()["error"]["type"], "invalid_request_error");
    assert_eq!(upstream.count().await, 1, "rejected before inference");

    // Another instance on the same database, as after a restart, replays the same record.
    let restarted = gateway_on(&upstream, &db).await;
    let replayed = create(&restarted, Some("k1"), "test-key", &request("hi")).await;
    assert_eq!(replayed.json(), first.json());
    assert_eq!(upstream.count().await, 1);
}

async fn gateway_on(upstream: &Upstream, db: &TestDb) -> Gateway {
    gateway(upstream, db, Some(TTL)).await
}

#[tokio::test]
async fn duplicate_in_flight_is_rejected_and_the_first_request_is_then_replayed() {
    let upstream = Upstream::start().await;
    let db = TestDb::new().await;
    let gateway = Arc::new(gateway(&upstream, &db, Some(TTL)).await);
    let started = upstream.started.notified();

    let held = tokio::spawn({
        let gateway = Arc::clone(&gateway);
        async move { create(&gateway, Some("k1"), "test-key", &request("hold")).await }
    });
    bounded("the first request to reach the model", started).await;
    let duplicate = create(&gateway, Some("k1"), "test-key", &request("hold")).await;
    assert_eq!(duplicate.status, StatusCode::CONFLICT, "{}", duplicate.text);
    assert_eq!(duplicate.json()["error"]["code"], "idempotency_request_in_progress");
    assert_eq!(duplicate.headers["retry-after"], "1");

    upstream.release.add_permits(1);
    let first = bounded("the held request", held).await.unwrap();
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    let retry = create(&gateway, Some("k1"), "test-key", &request("hold")).await;
    assert_eq!(retry.json()["id"], first.json()["id"]);
    assert_eq!(upstream.count().await, 1);
}

#[tokio::test]
async fn streamed_request_is_recorded_when_its_stream_ends_and_not_replayed() {
    let upstream = Upstream::start().await;
    let db = TestDb::new().await;
    let gateway = gateway(&upstream, &db, Some(TTL)).await;
    let body = json!({"model": "test-model", "input": "hi", "stream": true});

    let first = create(&gateway, Some("k1"), "test-key", &body).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    assert!(first.text.contains("response.completed"), "{}", first.text);
    let retry = bounded("the stream's record", async {
        loop {
            let retry = create(&gateway, Some("k1"), "test-key", &body).await;
            if retry.json()["error"]["code"] != "idempotency_request_in_progress" {
                return retry;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert_eq!(retry.status, StatusCode::CONFLICT, "{}", retry.text);
    assert_eq!(retry.json()["error"]["code"], "idempotency_replay_unavailable");
    assert_eq!(upstream.count().await, 1);
}

#[tokio::test]
async fn background_retry_returns_the_same_response_without_a_second_job() {
    let upstream = Upstream::start().await;
    let db = TestDb::new().await;
    let gateway = gateway(&upstream, &db, Some(TTL)).await;
    let body = json!({"model": "test-model", "input": "hi", "background": true});

    let queued = create(&gateway, Some("k1"), "test-key", &body).await;
    assert_eq!(queued.status, StatusCode::OK, "{}", queued.text);
    let id = queued.json()["id"].as_str().unwrap().to_owned();
    gateway.wait_for_status(&id, "completed").await;
    let retry = create(&gateway, Some("k1"), "test-key", &body).await;
    assert_eq!(retry.json()["id"], id.as_str());
    assert_eq!(
        retry.json()["status"],
        "completed",
        "the replay reports the current status"
    );
    assert_eq!(upstream.count().await, 1);
}

#[tokio::test]
async fn background_duplicate_while_the_job_runs_gets_the_same_response() {
    let upstream = Upstream::start().await;
    let db = TestDb::new().await;
    let gateway = gateway(&upstream, &db, Some(TTL)).await;
    let body = json!({"model": "test-model", "input": "hold", "background": true});
    let started = upstream.started.notified();

    let queued = create(&gateway, Some("k1"), "test-key", &body).await;
    assert_eq!(queued.status, StatusCode::OK, "{}", queued.text);
    let id = queued.json()["id"].as_str().unwrap().to_owned();
    bounded("the job to reach the model", started).await;
    let duplicate = create(&gateway, Some("k1"), "test-key", &body).await;
    assert_eq!(duplicate.status, StatusCode::OK, "{}", duplicate.text);
    assert_eq!(duplicate.json()["id"], id.as_str());
    assert!(
        matches!(duplicate.json()["status"].as_str(), Some("queued" | "in_progress")),
        "{}",
        duplicate.text
    );

    upstream.release.add_permits(1);
    gateway.wait_for_status(&id, "completed").await;
    assert_eq!(upstream.count().await, 1, "no second job");
}

#[tokio::test]
async fn deleted_response_is_not_replayed() {
    let upstream = Upstream::start().await;
    let db = TestDb::new().await;
    let gateway = gateway(&upstream, &db, Some(TTL)).await;

    let first = create(&gateway, Some("k1"), "test-key", &request("hi")).await;
    let id = first.json()["id"].as_str().unwrap().to_owned();
    let (status, _) = gateway.delete(&id).await;
    assert_eq!(status, StatusCode::OK);
    let retry = create(&gateway, Some("k1"), "test-key", &request("hi")).await;
    assert_eq!(retry.status, StatusCode::NOT_FOUND, "{}", retry.text);
    assert_eq!(upstream.count().await, 1);
}

#[tokio::test]
async fn keys_are_scoped_to_the_forwarded_credential() {
    let upstream = Upstream::start().await;
    let db = TestDb::new().await;
    let gateway = gateway(&upstream, &db, Some(TTL)).await;

    let alice = create(&gateway, Some("k1"), "key-alice", &request("hi")).await;
    let bob = create(&gateway, Some("k1"), "key-bob", &request("hi")).await;
    assert_eq!(bob.status, StatusCode::OK, "{}", bob.text);
    assert_ne!(alice.json()["id"], bob.json()["id"]);
    assert_eq!(upstream.count().await, 2);
}

#[tokio::test]
async fn keys_are_forwarded_unchanged_when_records_are_off_or_not_stored() {
    let upstream = Upstream::start().await;
    let db = TestDb::new().await;
    let off = gateway(&upstream, &db, None).await;
    for _ in 0..2 {
        let reply = create(&off, Some("k1"), "test-key", &request("hi")).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    }
    let on = gateway(&upstream, &db, Some(TTL)).await;
    let unstored = json!({"model": "test-model", "input": "hi", "store": false});
    for _ in 0..2 {
        let reply = create(&on, Some("k2"), "test-key", &unstored).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    }
    let calls = upstream.calls.lock().await;
    assert_eq!(calls.len(), 4);
    assert!(
        calls.iter().all(|(_, keyed)| *keyed),
        "an uncovered request keeps its header"
    );
}

#[tokio::test]
async fn malformed_key_is_rejected_before_inference() {
    let upstream = Upstream::start().await;
    let db = TestDb::new().await;
    let gateway = gateway(&upstream, &db, Some(TTL)).await;
    let reply = gateway
        .client
        .post(format!("{}/v1/responses", gateway.url))
        .bearer_auth("test-key")
        .header("Idempotency-Key", "k1")
        .header("Idempotency-Key", "k2")
        .json(&request("hi"))
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(upstream.count().await, 0);
}

#[tokio::test]
async fn upstream_error_frees_the_key_so_a_retry_runs_again() {
    let upstream = Upstream::start().await;
    let db = TestDb::new().await;
    let gateway = gateway(&upstream, &db, Some(TTL)).await;

    let failed = create(&gateway, Some("k1"), "test-key", &request("fail once")).await;
    assert!(failed.status.is_server_error(), "{}: {}", failed.status, failed.text);
    let retry = create(&gateway, Some("k1"), "test-key", &request("fail once")).await;
    assert_eq!(retry.status, StatusCode::OK, "{}", retry.text);
    assert_eq!(upstream.count().await, 2, "the retry ran inference again");
}
