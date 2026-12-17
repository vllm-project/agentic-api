//! Run against SQLite by default, or real Postgres with `TEST_POSTGRES_URL`.

use std::sync::Arc;
use std::time::Duration;

use agentic_core::storage::idempotency::{IdempotencyRecord, IdempotencyStore, IdempotencyStoreError};
use agentic_core::storage::{DbPool, create_pool_with_schema};
use agentic_core::types::idempotency::{IdempotencyScope, RequestHash};
use agentic_core::types::session_id::SessionTenant;
use tokio::sync::Barrier;

const TTL: Duration = Duration::from_secs(3600);

struct Database {
    url: String,
    _directory: Option<tempfile::TempDir>,
}

impl Database {
    async fn new() -> Self {
        if let Ok(base_url) = std::env::var("TEST_POSTGRES_URL") {
            let admin = agentic_core::storage::create_pool(Some(&base_url)).await.unwrap();
            let name = format!("idempotency_{}", uuid::Uuid::now_v7().simple());
            sqlx::query(&format!("CREATE DATABASE {name}"))
                .execute(admin.as_ref())
                .await
                .unwrap();
            admin.close().await;
            let mut url = reqwest::Url::parse(&base_url).unwrap();
            assert!(matches!(url.scheme(), "postgres" | "postgresql"));
            url.set_path(&name);
            Self {
                url: url.to_string(),
                _directory: None,
            }
        } else {
            let directory = tempfile::tempdir().unwrap();
            Self {
                url: format!("sqlite://{}", directory.path().join("idempotency.db").display()),
                _directory: Some(directory),
            }
        }
    }

    async fn open(&self) -> Arc<DbPool> {
        create_pool_with_schema(Some(&self.url)).await.unwrap()
    }
}

fn scope(subject: &str, key: &str) -> IdempotencyScope {
    IdempotencyScope::new(
        "/v1/responses",
        SessionTenant::Principal {
            issuer: "https://issuer.example",
            subject,
        },
        b"Bearer upstream",
        key,
    )
}

fn body(text: &str) -> RequestHash {
    RequestHash::new(format!(r#"{{"model":"m","input":"{text}"}}"#).as_bytes())
}

async fn claim(store: &IdempotencyStore, scope: &IdempotencyScope, request: &RequestHash) -> IdempotencyRecord {
    store.claim(scope, request, TTL).await.unwrap()
}

async fn rows(pool: &DbPool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM idempotency_keys")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn completed_key_replays_its_response_id_after_restart() {
    let database = Database::new().await;
    let pool = database.open().await;
    let store = IdempotencyStore::new(Arc::clone(&pool));
    let IdempotencyRecord::Claimed(lease) = claim(&store, &scope("alice", "k1"), &body("hi")).await else {
        panic!("a new key is claimed");
    };
    lease.complete(Some("resp_first".to_owned())).await.unwrap();
    store.shutdown().await;
    pool.close().await;

    let pool = database.open().await;
    let store = IdempotencyStore::new(Arc::clone(&pool));
    assert!(matches!(
        claim(&store, &scope("alice", "k1"), &body("hi")).await,
        IdempotencyRecord::Completed { response_id: Some(id) } if id == "resp_first"
    ));
    assert!(matches!(
        store.claim(&scope("alice", "k1"), &body("other"), TTL).await,
        Err(IdempotencyStoreError::Mismatch)
    ));
    assert_eq!(rows(&pool).await, 1);
    store.shutdown().await;
    pool.close().await;
}

#[tokio::test]
async fn in_flight_key_rejects_duplicates_and_different_bodies() {
    let database = Database::new().await;
    let pool = database.open().await;
    let store = IdempotencyStore::new(Arc::clone(&pool));
    let IdempotencyRecord::Claimed(lease) = claim(&store, &scope("alice", "k1"), &body("hi")).await else {
        panic!("a new key is claimed");
    };
    assert!(matches!(
        store.claim(&scope("alice", "k1"), &body("hi"), TTL).await,
        Err(IdempotencyStoreError::InFlight)
    ));
    assert!(matches!(
        store.claim(&scope("alice", "k1"), &body("other"), TTL).await,
        Err(IdempotencyStoreError::Mismatch)
    ));
    lease.complete(None).await.unwrap();
    assert!(matches!(
        claim(&store, &scope("alice", "k1"), &body("hi")).await,
        IdempotencyRecord::Completed { response_id: None }
    ));
    store.shutdown().await;
    pool.close().await;
}

#[tokio::test]
async fn keys_are_scoped_by_principal_and_credential() {
    let database = Database::new().await;
    let pool = database.open().await;
    let store = IdempotencyStore::new(Arc::clone(&pool));
    let other_credential = IdempotencyScope::new(
        "/v1/responses",
        SessionTenant::Principal {
            issuer: "https://issuer.example",
            subject: "alice",
        },
        b"Bearer other",
        "k1",
    );
    let mut leases = Vec::new();
    for scope in [
        scope("alice", "k1"),
        scope("bob", "k1"),
        other_credential,
        IdempotencyScope::new("/v1/responses", SessionTenant::Default, b"Bearer upstream", "k1"),
    ] {
        let IdempotencyRecord::Claimed(lease) = claim(&store, &scope, &body("hi")).await else {
            panic!("each scope owns its own key");
        };
        leases.push(lease);
    }
    assert_eq!(rows(&pool).await, 4);
    drop(leases);
    store.shutdown().await;
    pool.close().await;
}

#[tokio::test]
async fn concurrent_instances_admit_only_one_claim() {
    let database = Database::new().await;
    let first_pool = database.open().await;
    let second_pool = database.open().await;
    let first = IdempotencyStore::new(Arc::clone(&first_pool));
    let second = IdempotencyStore::new(Arc::clone(&second_pool));
    let barrier = Arc::new(Barrier::new(2));
    let race = |store: IdempotencyStore, barrier: Arc<Barrier>| async move {
        barrier.wait().await;
        store.claim(&scope("alice", "k1"), &body("hi"), TTL).await
    };
    let (left, right) = tokio::join!(
        race(first.clone(), Arc::clone(&barrier)),
        race(second.clone(), Arc::clone(&barrier))
    );
    let outcomes = [left, right];
    let claimed = outcomes
        .iter()
        .filter(|outcome| matches!(outcome, Ok(IdempotencyRecord::Claimed(_))))
        .count();
    let in_flight = outcomes
        .iter()
        .filter(|outcome| matches!(outcome, Err(IdempotencyStoreError::InFlight)))
        .count();
    assert_eq!((claimed, in_flight), (1, 1));
    drop(outcomes);
    first.shutdown().await;
    second.shutdown().await;
    first_pool.close().await;
    second_pool.close().await;
}

#[tokio::test]
async fn dropped_claim_releases_the_key_for_a_retry() {
    let database = Database::new().await;
    let pool = database.open().await;
    let store = IdempotencyStore::new(Arc::clone(&pool));
    let IdempotencyRecord::Claimed(lease) = claim(&store, &scope("alice", "k1"), &body("hi")).await else {
        panic!("a new key is claimed");
    };
    drop(lease);
    store.shutdown().await;
    assert_eq!(rows(&pool).await, 0);
    let store = IdempotencyStore::new(Arc::clone(&pool));
    assert!(matches!(
        claim(&store, &scope("alice", "k1"), &body("other")).await,
        IdempotencyRecord::Claimed(_)
    ));
    store.shutdown().await;
    pool.close().await;
}

#[tokio::test]
async fn awaited_release_frees_the_key_before_it_returns() {
    let database = Database::new().await;
    let pool = database.open().await;
    let store = IdempotencyStore::new(Arc::clone(&pool));
    let IdempotencyRecord::Claimed(lease) = claim(&store, &scope("alice", "k1"), &body("hi")).await else {
        panic!("a new key is claimed");
    };
    lease.release().await;
    assert_eq!(rows(&pool).await, 0, "the key is free as soon as release returns");
    assert!(matches!(
        claim(&store, &scope("alice", "k1"), &body("hi")).await,
        IdempotencyRecord::Claimed(_)
    ));
    store.shutdown().await;
    pool.close().await;
}

#[tokio::test]
async fn stopped_instance_lease_is_taken_over_and_its_completion_is_fenced() {
    let database = Database::new().await;
    let pool = database.open().await;
    let stopped = IdempotencyStore::new(Arc::clone(&pool));
    let IdempotencyRecord::Claimed(stale) = claim(&stopped, &scope("alice", "k1"), &body("hi")).await else {
        panic!("a new key is claimed");
    };
    // The instance stopped renewing: its lease is in the past.
    sqlx::query("UPDATE idempotency_keys SET lease_until = 0")
        .execute(pool.as_ref())
        .await
        .unwrap();
    let running = IdempotencyStore::new(Arc::clone(&pool));
    assert!(matches!(
        running.claim(&scope("alice", "k1"), &body("other"), TTL).await,
        Err(IdempotencyStoreError::Mismatch)
    ));
    let IdempotencyRecord::Claimed(lease) = claim(&running, &scope("alice", "k1"), &body("hi")).await else {
        panic!("an abandoned claim is taken over by the same request");
    };
    assert!(matches!(
        stale.complete(Some("resp_stale".to_owned())).await,
        Err(IdempotencyStoreError::LeaseLost)
    ));
    lease.complete(Some("resp_retry".to_owned())).await.unwrap();
    assert!(matches!(
        claim(&running, &scope("alice", "k1"), &body("hi")).await,
        IdempotencyRecord::Completed { response_id: Some(id) } if id == "resp_retry"
    ));
    stopped.shutdown().await;
    running.shutdown().await;
    pool.close().await;
}

#[tokio::test]
async fn expired_records_are_deleted_and_the_key_is_reusable() {
    let database = Database::new().await;
    let pool = database.open().await;
    let store = IdempotencyStore::new(Arc::clone(&pool));
    let IdempotencyRecord::Claimed(lease) = store
        .claim(&scope("alice", "k1"), &body("hi"), Duration::ZERO)
        .await
        .unwrap()
    else {
        panic!("a new key is claimed");
    };
    store.maintain().await.unwrap();
    assert_eq!(rows(&pool).await, 1, "a live claim is never expired");
    lease.complete(Some("resp_first".to_owned())).await.unwrap();
    assert!(matches!(
        claim(&store, &scope("alice", "k1"), &body("other")).await,
        IdempotencyRecord::Claimed(_)
    ));
    store.shutdown().await;

    let store = IdempotencyStore::new(Arc::clone(&pool));
    let IdempotencyRecord::Claimed(lease) = store
        .claim(&scope("bob", "k1"), &body("hi"), Duration::ZERO)
        .await
        .unwrap()
    else {
        panic!("a new key is claimed");
    };
    lease.complete(None).await.unwrap();
    store.maintain().await.unwrap();
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM idempotency_keys WHERE state = 'completed'")
        .fetch_one(pool.as_ref())
        .await
        .unwrap();
    assert_eq!(remaining, 0, "maintenance deletes expired completed records");
    store.shutdown().await;
    pool.close().await;
}
