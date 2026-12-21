//! Request-rate buckets shared by gateway instances over one database.
//!
//! Each caller's bucket is one GCRA theoretical arrival time, the same state the gateway's in-memory limiter
//! keeps, stored in application wall-clock microseconds. Instances that share a database therefore need
//! synchronized clocks: an instance whose clock runs ahead treats buckets as that much emptier.

use std::sync::Arc;
use std::time::SystemTime;

use super::models::rate_limit::{self, Charge};
use super::types::rate_limit::{micros_since_epoch, out_of_range, time_from_micros, time_out_of_range};
use super::{DbPool, StoreResult};
use crate::types::rate_limit::{BucketCharge, BucketRate, RateLimitBucketKey};

/// Shared request-rate buckets.
#[derive(Debug, Clone)]
pub struct RateLimitStore {
    pool: Arc<DbPool>,
}

impl RateLimitStore {
    #[must_use]
    pub fn new(pool: Arc<DbPool>) -> Self {
        Self { pool }
    }

    /// Charge one request to `key`'s bucket at `now`, atomically across every instance sharing the database.
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be reached or `now` is outside the stored time range.
    pub async fn charge(
        &self,
        key: &RateLimitBucketKey,
        rate: BucketRate,
        now: SystemTime,
    ) -> StoreResult<BucketCharge> {
        let now = micros_since_epoch(now)?;
        // Rounded up, so a sub-microsecond interval still spaces requests.
        let interval = i64::try_from(rate.interval.as_nanos().div_ceil(1000).max(1)).map_err(out_of_range)?;
        let tolerance = interval
            .checked_mul(i64::from(rate.burst.get() - 1))
            .ok_or_else(time_out_of_range)?;
        let charge = Charge {
            caller_key: key.as_str(),
            now,
            interval,
            fresh_arrival: now.checked_add(interval).ok_or_else(time_out_of_range)?,
            limit: now.checked_add(tolerance).ok_or_else(time_out_of_range)?,
        };
        if let Some(arrival) = rate_limit::charge(&self.pool, charge).await? {
            return Ok(BucketCharge::Admitted {
                arrival: time_from_micros(arrival)?,
            });
        }
        // The bucket was full. Its row can disappear in between only if a pruning instance's clock runs more than
        // the prune grace ahead; asking for a retry once the limit passes is then exact enough.
        let arrival = rate_limit::arrival(&self.pool, key.as_str())
            .await?
            .unwrap_or(charge.limit);
        Ok(BucketCharge::Limited {
            arrival: time_from_micros(arrival)?,
        })
    }

    /// Delete the buckets that were full again by `before`, which changes no decision made at or after it.
    /// Returns how many were deleted.
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be reached or `before` is outside the stored time range.
    pub async fn prune(&self, before: SystemTime) -> StoreResult<u64> {
        Ok(rate_limit::prune(&self.pool, micros_since_epoch(before)?).await?)
    }
}
