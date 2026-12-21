//! Request-rate buckets shared by every gateway instance on the persistence database.

use std::sync::Arc;
use std::time::SystemTime;

use crate::executor::ExecutorResult;
use crate::storage::{DbPool, RateLimitStore};
use crate::types::rate_limit::{BucketCharge, BucketRate, RateLimitBucketKey};

/// The persistence database's request-rate buckets; cheap to clone.
///
/// Times are wall-clock times, so instances that share the database need synchronized clocks.
#[derive(Debug, Clone)]
pub struct SharedRateLimits {
    store: RateLimitStore,
}

impl SharedRateLimits {
    #[must_use]
    pub fn new(pool: Arc<DbPool>) -> Self {
        Self {
            store: RateLimitStore::new(pool),
        }
    }

    /// Charge one request to `key`'s bucket at `now`, atomically across every instance on the database.
    ///
    /// # Errors
    ///
    /// Returns [`crate::executor::ExecutorError::Storage`] when the database cannot be reached or `now` is
    /// outside the stored time range.
    pub async fn charge(
        &self,
        key: &RateLimitBucketKey,
        rate: BucketRate,
        now: SystemTime,
    ) -> ExecutorResult<BucketCharge> {
        Ok(self.store.charge(key, rate, now).await?)
    }

    /// Delete the buckets that were full again by `before`, which changes no decision made at or after it.
    /// Returns how many were deleted.
    ///
    /// # Errors
    ///
    /// Returns [`crate::executor::ExecutorError::Storage`] when the database cannot be reached or `before` is
    /// outside the stored time range.
    pub async fn prune(&self, before: SystemTime) -> ExecutorResult<u64> {
        Ok(self.store.prune(before).await?)
    }
}
