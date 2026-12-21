//! Shared request-rate buckets. Runs against SQLite by default, or real Postgres with `TEST_POSTGRES_URL`.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agentic_core::executor::SharedRateLimits;
use agentic_core::storage::{DbPool, create_pool_with_schema};
use agentic_core::types::rate_limit::{BucketCharge, BucketRate, RateLimitBucketKey};
use tokio::sync::Barrier;

struct Database {
    url: String,
    _directory: Option<tempfile::TempDir>,
}

impl Database {
    async fn new() -> Self {
        if let Ok(base_url) = std::env::var("TEST_POSTGRES_URL") {
            let admin = agentic_core::storage::create_pool(Some(&base_url)).await.unwrap();
            let name = format!("rate_limits_{}", uuid::Uuid::now_v7().simple());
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
                url: format!("sqlite://{}", directory.path().join("rate_limits.db").display()),
                _directory: Some(directory),
            }
        }
    }

    async fn open(&self) -> Arc<DbPool> {
        create_pool_with_schema(Some(&self.url)).await.unwrap()
    }
}

const MINUTE: Duration = Duration::from_secs(60);

/// One request per minute, with `burst` at once.
fn per_minute(burst: u32) -> BucketRate {
    BucketRate {
        interval: MINUTE,
        burst: NonZeroU32::new(burst).unwrap(),
    }
}

fn key(name: &str) -> RateLimitBucketKey {
    RateLimitBucketKey::from_components(&[b"test", name.as_bytes()])
}

/// A fixed wall-clock time, so every arrival time is exact.
fn at(seconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_800_000_000 + seconds)
}

fn admitted(seconds: u64) -> BucketCharge {
    BucketCharge::Admitted { arrival: at(seconds) }
}

fn limited(seconds: u64) -> BucketCharge {
    BucketCharge::Limited { arrival: at(seconds) }
}

#[tokio::test]
async fn a_burst_is_admitted_then_one_request_per_interval() {
    let database = Database::new().await;
    let buckets = SharedRateLimits::new(database.open().await);
    let rate = per_minute(3);
    for arrival in [60, 120, 180] {
        assert_eq!(buckets.charge(&key("a"), rate, at(0)).await.unwrap(), admitted(arrival));
    }
    assert_eq!(
        buckets.charge(&key("a"), rate, at(0)).await.unwrap(),
        limited(180),
        "a full bucket is unchanged"
    );
    assert_eq!(buckets.charge(&key("a"), rate, at(59)).await.unwrap(), limited(180));
    assert_eq!(buckets.charge(&key("a"), rate, at(60)).await.unwrap(), admitted(240));
    assert_eq!(
        buckets.charge(&key("b"), rate, at(60)).await.unwrap(),
        admitted(120),
        "callers have independent buckets"
    );
}

#[tokio::test]
async fn an_idle_bucket_starts_again_from_now() {
    let database = Database::new().await;
    let buckets = SharedRateLimits::new(database.open().await);
    let rate = per_minute(2);
    assert_eq!(buckets.charge(&key("a"), rate, at(0)).await.unwrap(), admitted(60));
    assert_eq!(
        buckets.charge(&key("a"), rate, at(1000)).await.unwrap(),
        admitted(1060),
        "idle time does not bank requests beyond the burst"
    );
}

#[tokio::test]
async fn concurrent_charges_from_two_instances_never_exceed_the_burst() {
    const BURST: u32 = 5;
    const REQUESTS_PER_INSTANCE: usize = 20;
    let database = Database::new().await;
    let instances = [
        SharedRateLimits::new(database.open().await),
        SharedRateLimits::new(database.open().await),
    ];
    let start = Arc::new(Barrier::new(2 * REQUESTS_PER_INSTANCE));
    let mut requests = tokio::task::JoinSet::new();
    for buckets in instances {
        for _ in 0..REQUESTS_PER_INSTANCE {
            let (buckets, start) = (buckets.clone(), Arc::clone(&start));
            requests.spawn(async move {
                start.wait().await;
                buckets.charge(&key("a"), per_minute(BURST), at(0)).await.unwrap()
            });
        }
    }
    let mut arrivals = Vec::new();
    while let Some(charge) = requests.join_next().await {
        if let BucketCharge::Admitted { arrival } = charge.unwrap() {
            arrivals.push(arrival);
        }
    }
    arrivals.sort();
    let expected: Vec<_> = (1..=u64::from(BURST)).map(|request| at(request * 60)).collect();
    assert_eq!(arrivals, expected, "exactly the burst is admitted, each request once");
}

#[tokio::test]
async fn pruning_deletes_only_buckets_that_are_full_again() {
    let database = Database::new().await;
    let buckets = SharedRateLimits::new(database.open().await);
    let rate = per_minute(1);
    assert_eq!(buckets.charge(&key("idle"), rate, at(0)).await.unwrap(), admitted(60));
    assert_eq!(
        buckets.charge(&key("active"), rate, at(30)).await.unwrap(),
        admitted(90)
    );
    assert_eq!(buckets.prune(at(60)).await.unwrap(), 1);
    assert_eq!(
        buckets.charge(&key("active"), rate, at(60)).await.unwrap(),
        limited(90),
        "the active bucket survived"
    );
    assert_eq!(buckets.prune(at(90)).await.unwrap(), 1);
    assert_eq!(buckets.prune(at(90)).await.unwrap(), 0);
}
