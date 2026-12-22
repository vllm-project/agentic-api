//! The `database` backend: buckets shared by every gateway instance on one
//! persistence database.
//!
//! Charging a request is one atomic upsert of its caller's row, so instances
//! racing on one caller never admit more than its burst while the database
//! answers. Each instance also keeps the arrival time the database last returned
//! for a caller in its key map, and rejects a caller that time shows over the
//! limit without a round trip. A full key map only stops that caching: every
//! caller is still charged to its own row.
//!
//! `fail_open` admits a request the database fails or does not answer. While the
//! database is not being asked after a timeout, it charges that key map as the
//! memory backend does, so a hung database does not leave those requests unlimited.
//!
//! The database stores wall-clock times, so instances need synchronized clocks.

use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use agentic_core::executor::{ExecutorError, SharedRateLimits};
use agentic_core::types::rate_limit::{BucketCharge, BucketRate, RateLimitBucketKey};
use tokio::time::{Instant, timeout};
use tracing::warn;

use super::{Decision, RateLimitConfig, RateLimitFailureMode, RateLimitKey, RateLimiter};
use crate::telemetry::rate_limit::RateLimitMetrics;

/// Longest a request waits on the database before the failure mode decides it.
const STORE_TIMEOUT: Duration = Duration::from_secs(1);
/// How long after a timeout the failure mode decides requests without asking the database. After that one
/// request at a time asks again, so once a request has timed out, a hung database keeps at most one request per
/// instance waiting on it.
const STORE_RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// Minimum spacing between warnings that the database could not charge a request.
const STORE_WARNING_INTERVAL: Duration = Duration::from_secs(60);
/// The wait a fail-closed rejection asks for, since the bucket's own is unknown.
const FAIL_CLOSED_RETRY_AFTER: Duration = Duration::from_secs(1);

/// The database backend of one limiter.
#[derive(Debug)]
pub(super) struct SharedBuckets {
    store: Option<SharedRateLimits>,
    rate: BucketRate,
    failure_mode: RateLimitFailureMode,
    metrics: RateLimitMetrics,
    health: Mutex<StoreHealth>,
}

/// When the database may be asked again after a timeout, and when a failure was last logged.
#[derive(Debug, Default)]
struct StoreHealth {
    retry_at: Option<Instant>,
    last_warning: Option<Instant>,
}

/// Why the database could not charge a request.
#[derive(Debug, thiserror::Error)]
enum StoreFailure {
    #[error("storage is disabled")]
    NoStorage,
    #[error("the database timed out less than {} ms ago", STORE_RETRY_INTERVAL.as_millis())]
    RecentlyTimedOut,
    #[error("the database did not answer within {} ms", STORE_TIMEOUT.as_millis())]
    TimedOut,
    #[error(transparent)]
    Storage(Box<ExecutorError>),
}

impl SharedBuckets {
    pub(super) fn new(config: RateLimitConfig, failure_mode: RateLimitFailureMode) -> Self {
        Self {
            store: None,
            rate: BucketRate {
                interval: config.interval(),
                burst: config.burst(),
            },
            failure_mode,
            metrics: RateLimitMetrics::from_global(),
            health: Mutex::default(),
        }
    }

    pub(super) fn set_store(&mut self, store: Option<SharedRateLimits>) {
        self.store = store;
    }

    async fn charge(&self, key: &RateLimitKey, now: SystemTime) -> Result<BucketCharge, StoreFailure> {
        let store = self.store.as_ref().ok_or(StoreFailure::NoStorage)?;
        let probe = {
            let mut health = self.health();
            let started = Instant::now();
            match health.retry_at {
                Some(retry_at) if started < retry_at => return Err(StoreFailure::RecentlyTimedOut),
                // This request asks whether the database has recovered; the failure mode decides the others.
                Some(_) => {
                    health.retry_at = Some(started + STORE_TIMEOUT + STORE_RETRY_INTERVAL);
                    true
                }
                None => false,
            }
        };
        // A charge that times out may still commit; the failure mode decides the request either way.
        let charge = timeout(STORE_TIMEOUT, store.charge(&bucket_key(key, self.rate), self.rate, now))
            .await
            .map_err(|_| StoreFailure::TimedOut)?;
        if probe {
            self.health().retry_at = None;
        }
        charge.map_err(|error| StoreFailure::Storage(Box::new(error)))
    }

    /// Start the wait after a timeout, and log that the database could not charge a request.
    fn note(&self, failure: &StoreFailure) {
        let now = Instant::now();
        let mut health = self.health();
        match failure {
            // The timeout that started the wait was logged.
            StoreFailure::RecentlyTimedOut => return,
            StoreFailure::TimedOut => health.retry_at = Some(now + STORE_RETRY_INTERVAL),
            StoreFailure::NoStorage | StoreFailure::Storage(_) => {}
        }
        if health
            .last_warning
            .is_none_or(|warned| now.duration_since(warned) >= STORE_WARNING_INTERVAL)
        {
            health.last_warning = Some(now);
            warn!(
                error = %failure,
                failure_mode = ?self.failure_mode,
                "rate limiter could not charge the database; its failure mode decides requests until it recovers"
            );
        }
    }

    fn health(&self) -> MutexGuard<'_, StoreHealth> {
        // Never held across an await, and every value is valid, so a poisoned lock is still usable.
        self.health.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl RateLimiter {
    /// Charge one request to `key`'s bucket in the database.
    pub(super) async fn charge_shared(&self, shared: &SharedBuckets, key: RateLimitKey) -> Decision {
        let now = Instant::now();
        let cached = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .arrivals
            .get(&key)
            .copied();
        if let Some(arrival) = cached
            && arrival > now + self.tolerance
        {
            return self.limited(arrival, now);
        }
        let (wall_clock, now) = (SystemTime::now(), Instant::now());
        let (arrival, admitted) = match shared.charge(&key, wall_clock).await {
            Ok(BucketCharge::Admitted { arrival }) => (arrival, true),
            Ok(BucketCharge::Limited { arrival }) => (arrival, false),
            Err(failure) => return self.fail(shared, key, &failure),
        };
        // The same distance ahead on the monotonic clock the key map uses.
        let arrival = now + arrival.duration_since(wall_clock).unwrap_or_default();
        self.remember(key, arrival);
        if admitted {
            Decision::Allowed
        } else {
            self.limited(arrival, Instant::now())
        }
    }

    /// The failure mode's decision for a request the database could not charge.
    fn fail(&self, shared: &SharedBuckets, key: RateLimitKey, failure: &StoreFailure) -> Decision {
        shared.note(failure);
        let decision = match (shared.failure_mode, failure) {
            (RateLimitFailureMode::FailClosed, _) => Decision::Limited {
                retry_after: FAIL_CLOSED_RETRY_AFTER,
                reset: FAIL_CLOSED_RETRY_AFTER,
            },
            // The database was not asked, so the request is charged on arrival to this instance's own bucket, as
            // on the memory backend. The bucket continues from the arrival the database last returned and counts
            // only what this instance serves, so it does not reject a caller within the limit.
            (RateLimitFailureMode::FailOpen, StoreFailure::NoStorage | StoreFailure::RecentlyTimedOut) => {
                self.check(key)
            }
            // A request that waited on the database is admitted uncharged: a charge dated after the wait could
            // reject the caller's next request while it is within its limit.
            (RateLimitFailureMode::FailOpen, StoreFailure::TimedOut | StoreFailure::Storage(_)) => Decision::Allowed,
        };
        shared
            .metrics
            .record_store_failure(!matches!(decision, Decision::Limited { .. }));
        decision
    }

    /// Cache the database's `arrival` for `key`, if the key map has room.
    fn remember(&self, key: RateLimitKey, arrival: Instant) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.arrivals.contains_key(&key) && !self.make_room(&mut state, Instant::now()) {
            return;
        }
        let cached = state.arrivals.entry(key).or_insert(arrival);
        *cached = (*cached).max(arrival);
    }

    fn limited(&self, arrival: Instant, now: Instant) -> Decision {
        Decision::Limited {
            retry_after: arrival.saturating_duration_since(now + self.tolerance),
            reset: arrival.saturating_duration_since(now),
        }
    }
}

/// The database bucket of `key` at `rate`. Each rate has its own buckets, so instances with different settings
/// never mix them, and a new rate or burst starts every caller with a full bucket, as a restart does in memory. The
/// database path never charges the memory backend's overflow bucket, but it maps to a bucket like any other key.
fn bucket_key(key: &RateLimitKey, rate: BucketRate) -> RateLimitBucketKey {
    let (interval, burst) = (rate.interval.as_nanos().to_be_bytes(), rate.burst.get().to_be_bytes());
    match key {
        RateLimitKey::Principal { issuer, subject } => RateLimitBucketKey::from_components(&[
            &interval,
            &burst,
            b"principal",
            issuer.as_bytes(),
            subject.as_bytes(),
        ]),
        RateLimitKey::Peer(IpAddr::V4(address)) => {
            RateLimitBucketKey::from_components(&[&interval, &burst, b"peer", &address.octets()])
        }
        RateLimitKey::Peer(IpAddr::V6(network)) => {
            RateLimitBucketKey::from_components(&[&interval, &burst, b"peer", &network.octets()])
        }
        RateLimitKey::Anonymous => RateLimitBucketKey::from_components(&[&interval, &burst, b"anonymous"]),
        RateLimitKey::Overflow => RateLimitBucketKey::from_components(&[&interval, &burst, b"overflow"]),
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ScopeMetrics};
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};

    use agentic_core::config::{Config, PostgresConfig, ResponsesConfig, SqliteConfig, ToolRuntimeConfig};
    use agentic_core::executor::{DEFAULT_MAX_REQUEST_BODY_SIZE_BYTES, ExecutionContext};
    use agentic_core::types::model_capabilities::ModelCapabilities;

    use super::*;

    struct Harness {
        limiter: RateLimiter,
        provider: SdkMeterProvider,
        exporter: InMemoryMetricExporter,
    }

    /// One request per minute and no database, with the store-failure counter on a test meter.
    fn without_database(failure_mode: RateLimitFailureMode) -> Harness {
        let config = RateLimitConfig::new(NonZeroU32::MIN, None)
            .unwrap()
            .with_database(failure_mode);
        let mut limiter = RateLimiter::new(config).with_shared_buckets(None);
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        limiter.shared.as_mut().unwrap().metrics = RateLimitMetrics::new(&provider.meter("test"));
        Harness {
            limiter,
            provider,
            exporter,
        }
    }

    impl Harness {
        /// The store-failure count for each decision.
        fn store_failures(&self) -> Vec<(String, u64)> {
            self.provider.force_flush().unwrap();
            let exports = self.exporter.get_finished_metrics().unwrap();
            let Some(export) = exports.last() else {
                return Vec::new();
            };
            let mut counts = Vec::new();
            for metric in export.scope_metrics().flat_map(ScopeMetrics::metrics) {
                if metric.name() != "agentic.rate_limit.store.failures" {
                    continue;
                }
                let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
                    panic!("unexpected aggregation {:?}", metric.data());
                };
                for point in sum.data_points() {
                    let decision = point
                        .attributes()
                        .find(|attribute| attribute.key.as_str() == "agentic.rate_limit.decision")
                        .map(|attribute| attribute.value.to_string())
                        .unwrap();
                    counts.push((decision, point.value()));
                }
            }
            counts
        }
    }

    #[tokio::test(start_paused = true)]
    async fn fail_open_charges_this_instances_own_bucket() {
        let harness = without_database(RateLimitFailureMode::FailOpen);
        let minute = Duration::from_mins(1);
        assert_eq!(harness.limiter.charge(RateLimitKey::Anonymous).await, Decision::Allowed);
        assert_eq!(
            harness.limiter.charge(RateLimitKey::Anonymous).await,
            Decision::Limited {
                retry_after: minute,
                reset: minute
            },
            "the caller used its burst on this instance"
        );
        assert_eq!(
            harness.limiter.charge(RateLimitKey::Peer([192, 0, 2, 7].into())).await,
            Decision::Allowed,
            "another caller has its own bucket"
        );

        tokio::time::advance(minute).await;
        assert_eq!(
            harness.limiter.charge(RateLimitKey::Anonymous).await,
            Decision::Allowed,
            "a caller pacing at the limit is admitted"
        );
        assert_eq!(harness.store_failures(), [("admitted".to_owned(), 3)]);
    }

    #[tokio::test]
    async fn fail_closed_rejects_with_a_one_second_retry() {
        let harness = without_database(RateLimitFailureMode::FailClosed);
        for _ in 0..2 {
            assert_eq!(
                harness.limiter.charge(RateLimitKey::Anonymous).await,
                Decision::Limited {
                    retry_after: FAIL_CLOSED_RETRY_AFTER,
                    reset: FAIL_CLOSED_RETRY_AFTER
                }
            );
        }
        assert_eq!(harness.store_failures(), [("rejected".to_owned(), 2)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cached_caller_over_its_limit_is_rejected_without_asking_the_database() {
        // A request that asked the database would be counted as a store failure.
        let harness = without_database(RateLimitFailureMode::FailOpen);
        let arrival = Instant::now() + Duration::from_secs(90);
        harness
            .limiter
            .state
            .lock()
            .unwrap()
            .arrivals
            .insert(RateLimitKey::Anonymous, arrival);
        assert_eq!(
            harness.limiter.charge(RateLimitKey::Anonymous).await,
            Decision::Limited {
                retry_after: Duration::from_secs(90),
                reset: Duration::from_secs(90)
            }
        );
        assert!(harness.store_failures().is_empty(), "the database was not asked");

        tokio::time::advance(Duration::from_secs(90)).await;
        assert_eq!(harness.limiter.charge(RateLimitKey::Anonymous).await, Decision::Allowed);
        assert_eq!(harness.store_failures(), [("admitted".to_owned(), 1)]);
    }

    #[tokio::test]
    async fn a_full_key_map_still_charges_each_caller_its_own_database_bucket() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::from_config(&Config {
            llm_api_base: "http://127.0.0.1:9".to_owned(),
            openai_api_key: None,
            llm_ready_timeout_s: 5.0,
            llm_ready_interval_s: 0.1,
            skip_llm_ready_check: true,
            db_url: Some(format!("sqlite://{}", directory.path().join("limits.db").display())),
            postgres: PostgresConfig::default(),
            sqlite: SqliteConfig::default(),
            max_request_body_size: DEFAULT_MAX_REQUEST_BODY_SIZE_BYTES,
            tools: ToolRuntimeConfig::default(),
            responses: ResponsesConfig::default(),
            model_capabilities: ModelCapabilities::default(),
        })
        .await
        .unwrap();
        // One request per minute, and room to remember one caller.
        let config = RateLimitConfig::new(NonZeroU32::MIN, None)
            .unwrap()
            .with_database(RateLimitFailureMode::FailClosed);
        let limiter = RateLimiter::with_max_keys(config, 1).with_shared_buckets(context.shared_rate_limits());
        let peer = |last: u8| RateLimitKey::Peer(IpAddr::from([192, 0, 2, last]));

        for last in 1..=3 {
            assert_eq!(limiter.charge(peer(last)).await, Decision::Allowed, "caller {last}");
        }
        assert_eq!(
            limiter.state.lock().unwrap().arrivals.len(),
            1,
            "only the first caller is cached"
        );
        assert!(
            matches!(limiter.charge(peer(3)).await, Decision::Limited { reset, .. } if reset > Duration::from_secs(1)),
            "the database limits a caller the key map had no room for"
        );
    }

    #[test]
    fn every_caller_has_its_own_database_bucket() {
        let principal = |issuer: &str, subject: &str| RateLimitKey::Principal {
            issuer: issuer.to_owned(),
            subject: subject.to_owned(),
        };
        let keys = [
            principal("https://issuer.example", "alice"),
            principal("https://issuer.example", "bob"),
            principal("https://issuer.example/a", "lice"),
            RateLimitKey::Peer("192.0.2.7".parse().unwrap()),
            RateLimitKey::Peer("192.0.2.8".parse().unwrap()),
            RateLimitKey::Peer("2001:db8:1:2::".parse().unwrap()),
            RateLimitKey::Anonymous,
            RateLimitKey::Overflow,
        ];
        let rate = |burst| BucketRate {
            interval: Duration::from_secs(1),
            burst: NonZeroU32::new(burst).unwrap(),
        };
        let buckets: std::collections::HashSet<_> = keys.iter().map(|key| bucket_key(key, rate(2))).collect();
        assert_eq!(buckets.len(), keys.len());
        let alice = principal("https://issuer.example", "alice");
        assert_eq!(
            bucket_key(&alice, rate(2)),
            bucket_key(&alice, rate(2)),
            "a caller's bucket is the same on every instance"
        );
        assert_ne!(
            bucket_key(&alice, rate(2)),
            bucket_key(&alice, rate(3)),
            "a new burst starts a new bucket"
        );
    }
}
