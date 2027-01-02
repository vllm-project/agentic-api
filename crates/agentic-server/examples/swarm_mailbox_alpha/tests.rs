use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde::de::DeserializeOwned;
use tokio::net::TcpListener;
use tower::ServiceExt;
use uuid::Uuid;

use agentic_core::types::swarm_alpha::{BroadcastReceipt, Completed, Delivery, EventPage, Message};

use crate::{AgentConfiguration, Configuration, Service, router, serve};

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccc";
const D: &str = "dddddddddddddddddddddddddddddddd";
const READER: &str = "rrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrr";

fn config(generation: i64) -> Configuration {
    Configuration {
        swarm: "test".into(),
        reviewer_token: READER.into(),
        agents: vec![
            AgentConfiguration {
                id: "a".into(),
                generation: 1,
                attempt_id: "a1".into(),
                token: A.into(),
            },
            AgentConfiguration {
                id: "b".into(),
                generation,
                attempt_id: format!("b{generation}"),
                token: if generation == 1 { B } else { C }.into(),
            },
        ],
    }
}

struct Database(std::path::PathBuf);

impl Database {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("swarm-alpha-{}.sqlite", Uuid::now_v7())))
    }

    fn url(&self) -> String {
        format!("sqlite://{}", self.0.display())
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}

async fn call(
    app: &Router,
    method: &str,
    path: &str,
    token: &str,
    key: Option<&str>,
    body: &str,
) -> (StatusCode, Vec<u8>) {
    let mut request = Request::builder()
        .method(method)
        .uri(format!("/v1alpha1/swarms/test/{path}"))
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json");
    if let Some(key) = key {
        request = request.header("Idempotency-Key", key);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    (
        status,
        to_bytes(response.into_body(), 64 * 1024).await.unwrap().to_vec(),
    )
}

fn parse<T: DeserializeOwned>((status, body): (StatusCode, Vec<u8>), expected: StatusCode) -> T {
    assert_eq!(status, expected, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}

async fn send(app: &Router, expected: StatusCode) -> Message {
    parse(
        call(
            app,
            "POST",
            "messages",
            A,
            Some("send-1"),
            r#"{"recipient":"b","content":"hello"}"#,
        )
        .await,
        expected,
    )
}

async fn claim(app: &Router, token: &str) -> Delivery {
    parse(
        call(app, "POST", "deliveries/claim", token, None, "").await,
        StatusCode::OK,
    )
}

async fn get_events(app: &Router, after: i64) -> EventPage {
    parse(
        call(app, "GET", &format!("events?after={after}"), READER, None, "").await,
        StatusCode::OK,
    )
}

#[tokio::test]
async fn round_trip_without_observer_side_effect_and_lost_response_retry() {
    let database = Database::new();
    let app = router(Service::new(config(1), &database.url()).await.unwrap());
    let message = send(&app, StatusCode::CREATED).await;
    let duplicate = send(&app, StatusCode::OK).await;
    assert_eq!(message.id, duplicate.id);
    assert_eq!(message.author, "a");
    let detail = format!("messages/{}", message.id);
    assert_eq!(call(&app, "GET", &detail, A, None, "").await.0, StatusCode::FORBIDDEN);
    let copied: Message = parse(call(&app, "GET", &detail, READER, None, "").await, StatusCode::OK);
    assert_eq!(copied.content, "hello");
    let before = get_events(&app, 0).await;
    assert_eq!(before.data.len(), 1);
    let delivery = claim(&app, B).await;
    assert_eq!(delivery.message.id, message.id);
    assert_eq!(claim(&app, B).await.receipt, delivery.receipt);

    let path = format!("messages/{}/complete", message.id);
    let body = format!(r#"{{"receipt":"{}","reply":"ack hello"}}"#, delivery.receipt);
    let settled: Completed = parse(
        call(&app, "POST", &path, B, Some("complete-1"), &body).await,
        StatusCode::OK,
    );
    let retried: Completed = parse(
        call(&app, "POST", &path, B, Some("complete-1"), &body).await,
        StatusCode::OK,
    );
    assert_eq!(settled.reply_message_id, retried.reply_message_id);
    assert_eq!(
        call(&app, "POST", "deliveries/claim", B, None, "").await.0,
        StatusCode::NO_CONTENT
    );
    let reply = claim(&app, A).await;
    assert_eq!(reply.message.id, settled.reply_message_id.unwrap());
    assert_eq!(reply.message.reply_to_message_id, Some(message.id));
    assert_eq!(reply.message.content, "ack hello");
    let after = get_events(&app, before.next_cursor).await;
    assert_eq!(after.data.len(), 4);
    assert!(after.data.windows(2).all(|pair| pair[0].id < pair[1].id));
    assert!(get_events(&app, after.next_cursor).await.data.is_empty());
}

#[tokio::test]
async fn durable_generation_fences_old_broker_and_old_delivery() {
    let database = Database::new();
    let initial = router(Service::new(config(1), &database.url()).await.unwrap());
    let message = send(&initial, StatusCode::CREATED).await;
    let old = claim(&initial, B).await;
    let replaced = router(Service::new(config(2), &database.url()).await.unwrap());
    let path = format!("messages/{}/complete", message.id);
    let stale = format!(r#"{{"receipt":"{}","reply":"stale"}}"#, old.receipt);
    assert_eq!(
        call(&initial, "POST", &path, B, Some("done"), &stale).await.0,
        StatusCode::CONFLICT
    );
    assert!(Service::new(config(1), &database.url()).await.is_err());
    assert_eq!(
        call(&replaced, "POST", "deliveries/claim", B, None, "").await.0,
        StatusCode::FORBIDDEN
    );
    // A replacement can replay completed work but must re-claim pending work.
    assert_eq!(
        call(&replaced, "POST", &path, C, Some("done"), &stale).await.0,
        StatusCode::CONFLICT
    );
    let new = claim(&replaced, C).await;
    assert_eq!(new.message.id, message.id);
    assert_ne!(new.receipt, old.receipt);
    assert_eq!(
        call(&replaced, "POST", &path, C, Some("done"), &stale).await.0,
        StatusCode::CONFLICT
    );
    let body = format!(r#"{{"receipt":"{}"}}"#, new.receipt);
    assert_eq!(
        call(&replaced, "POST", &path, C, Some("done"), &body).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn failed_bind_preserves_active_worker_generation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let database = Database::new();
    let app = router(Service::new(config(1), &database.url()).await.unwrap());
    send(&app, StatusCode::CREATED).await;
    let active = claim(&app, B).await;

    let error = serve(listener.local_addr().unwrap(), config(2), &database.url())
        .await
        .expect_err("the original listener owns the port");
    assert_eq!(
        error.downcast::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::AddrInUse
    );
    assert_eq!(claim(&app, B).await.receipt, active.receipt);
}

#[tokio::test]
async fn unsuccessful_completion_rolls_back_reply_and_events() {
    let database = Database::new();
    let app = router(Service::new(config(1), &database.url()).await.unwrap());
    let message = send(&app, StatusCode::CREATED).await;
    let delivery = claim(&app, B).await;
    let pool = sqlx::SqlitePool::connect(&database.url()).await.unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_completion BEFORE UPDATE OF reply_id ON mailbox_messages
                 BEGIN SELECT RAISE(ABORT, 'test rollback'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let path = format!("messages/{}/complete", message.id);
    let body = format!(r#"{{"receipt":"{}","reply":"ack"}}"#, delivery.receipt);
    assert_eq!(
        call(&app, "POST", &path, B, Some("done"), &body).await.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        call(&app, "POST", "deliveries/claim", A, None, "").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(get_events(&app, 0).await.data.len(), 2);
    sqlx::query("DROP TRIGGER fail_completion")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        call(&app, "POST", &path, B, Some("done"), &body).await.0,
        StatusCode::OK
    );
    assert_eq!(claim(&app, A).await.message.content, "ack");
}

#[path = "tests/broadcast.rs"]
mod broadcast;

#[tokio::test]
async fn replacement_can_replay_only_an_exact_settled_completion() {
    let database = Database::new();
    let app = router(Service::new(config(1), &database.url()).await.unwrap());
    let message = send(&app, StatusCode::CREATED).await;
    let lease = claim(&app, B).await;
    let path = format!("messages/{}/complete", message.id);
    let body = format!(r#"{{"receipt":"{}","reply":"done"}}"#, lease.receipt);
    let settled: Completed = parse(call(&app, "POST", &path, B, Some("done"), &body).await, StatusCode::OK);
    let before = get_events(&app, 0).await;
    let replacement = router(Service::new(config(2), &database.url()).await.unwrap());
    let replay: Completed = parse(
        call(&replacement, "POST", &path, C, Some("done"), &body).await,
        StatusCode::OK,
    );
    assert_eq!(settled.reply_message_id, replay.reply_message_id);
    assert_eq!(
        call(&app, "POST", &path, B, Some("done"), &body).await.0,
        StatusCode::CONFLICT
    );
    for (key, payload) in [
        ("other", body.clone()),
        ("done", body.replace("done", "changed")),
        ("done", body.replace(&lease.receipt, "wrong")),
    ] {
        assert_eq!(
            call(&replacement, "POST", &path, C, Some(key), &payload).await.0,
            StatusCode::CONFLICT
        );
    }
    assert!(get_events(&replacement, before.next_cursor).await.data.is_empty());
}

#[tokio::test]
async fn guarded_claim_does_not_lease_unrelated_work_or_skip_the_head() {
    let database = Database::new();
    let app = router(Service::new(config(1), &database.url()).await.unwrap());
    let direct = send(&app, StatusCode::CREATED).await;
    let later: BroadcastReceipt = parse(
        call(&app, "POST", "broadcasts", A, Some("next"), r#"{"content":"later"}"#).await,
        StatusCode::CREATED,
    );
    let guarded = format!("deliveries/claim?expected_broadcast_id={}", later.id);
    assert_eq!(call(&app, "POST", &guarded, B, None, "").await.0, StatusCode::CONFLICT);
    assert_eq!(get_events(&app, 0).await.data.len(), 2);
    let first = claim(&app, B).await;
    assert_eq!(first.message.id, direct.id);
    let path = format!("messages/{}/complete", direct.id);
    let body = format!(r#"{{"receipt":"{}"}}"#, first.receipt);
    assert_eq!(call(&app, "POST", &path, B, Some("ack"), &body).await.0, StatusCode::OK);
    let second: Delivery = parse(call(&app, "POST", &guarded, B, None, "").await, StatusCode::OK);
    assert_eq!(second.message.broadcast_id, Some(later.id));
}

#[tokio::test]
async fn expired_receipt_remains_valid_only_until_reclaim() {
    for reclaim in [false, true] {
        let database = Database::new();
        let app = router(Service::new(config(1), &database.url()).await.unwrap());
        let message = send(&app, StatusCode::CREATED).await;
        let first = claim(&app, B).await;
        let pool = sqlx::SqlitePool::connect(&database.url()).await.unwrap();
        sqlx::query("UPDATE mailbox_messages SET lease_until = 0 WHERE id = ?")
            .bind(&message.id)
            .execute(&pool)
            .await
            .unwrap();

        let path = format!("messages/{}/complete", message.id);
        let mut body = format!(r#"{{"receipt":"{}","reply":"done"}}"#, first.receipt);
        if reclaim {
            let next = claim(&app, B).await;
            assert_ne!(first.receipt, next.receipt);
            assert_eq!(
                call(&app, "POST", &path, B, Some("done"), &body).await.0,
                StatusCode::CONFLICT
            );
            body = body.replace(&first.receipt, &next.receipt);
        }
        let complete = || call(&app, "POST", &path, B, Some("done"), &body);
        let result: Completed = parse(complete().await, StatusCode::OK);
        let replay: Completed = parse(complete().await, StatusCode::OK);
        assert_eq!(result.reply_message_id, replay.reply_message_id);
        assert_eq!(get_events(&app, 0).await.data.len(), if reclaim { 5 } else { 4 });
        assert_eq!(claim(&app, A).await.message.id, result.reply_message_id.unwrap());
    }
}

#[tokio::test]
async fn restart_requires_the_same_credentials_and_replacement_requires_fresh_ones() {
    let database = Database::new();
    let url = database.url();
    Service::new(config(1), &url).await.unwrap();
    for (generation, attempt, token) in [(2, "b2", B), (2, "b1", C), (1, "b1", C), (1, "b2", C)] {
        let mut invalid = config(generation);
        invalid.agents[1].attempt_id = attempt.into();
        invalid.agents[1].token = token.into();
        assert!(Service::new(invalid, &url).await.is_err());
    }
    // No failed configuration advanced the generation or consumed a new token.
    Service::new(config(1), &url).await.unwrap();
    Service::new(config(2), &url).await.unwrap();
    Service::new(config(2), &url).await.unwrap();

    let mut reused_token = config(3);
    reused_token.agents[1].token = B.into();
    assert!(Service::new(reused_token, &url).await.is_err());
    let mut reused_attempt = config(3);
    reused_attempt.agents[1].attempt_id = "b1".into();
    reused_attempt.agents[1].token = D.into();
    assert!(Service::new(reused_attempt, &url).await.is_err());
    let mut reviewer = config(2);
    reviewer.reviewer_token = B.into();
    assert!(Service::new(reviewer, &url).await.is_err());
}

#[tokio::test]
async fn concurrent_replacements_cannot_share_a_generation() {
    let database = Database::new();
    let url = database.url();
    Service::new(config(1), &url).await.unwrap();
    let mut other = config(2);
    other.agents[1].token = D.into();
    other.agents[1].attempt_id = "other".into();
    let (first, second) = tokio::join!(Service::new(config(2), &url), Service::new(other, &url));
    assert_ne!(first.is_ok(), second.is_ok());
    let (winner, loser) = if first.is_ok() { (C, D) } else { (D, C) };
    let app = router(first.or(second).unwrap());
    let message = send(&app, StatusCode::CREATED).await;
    assert_eq!(
        call(&app, "POST", "deliveries/claim", loser, None, "").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(claim(&app, winner).await.message.id, message.id);
}

#[tokio::test]
async fn missing_credential_history_cannot_silently_enroll_a_replacement() {
    let database = Database::new();
    let url = database.url();
    let original = router(Service::new(config(1), &url).await.unwrap());
    let message = send(&original, StatusCode::CREATED).await;
    drop(original);
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    // Simulate the previous alpha schema, which recorded no token digests.
    sqlx::query("DROP TABLE mailbox_credentials")
        .execute(&pool)
        .await
        .unwrap();
    for generation in [1, 2] {
        let error = Service::new(config(generation), &url).await.err().unwrap();
        assert!(error.to_string().contains("missing worker credential history"));
    }
    let pending: String = sqlx::query_scalar("SELECT id FROM mailbox_messages WHERE settled = 0")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(pending, message.id);
}
