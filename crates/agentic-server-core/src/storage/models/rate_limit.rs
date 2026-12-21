//! SQL for the shared request-rate buckets in `rate_limit_buckets`.
//!
//! A bucket is one GCRA theoretical arrival time. Charging a request is one upsert, so concurrent gateway
//! instances can never admit more than the bucket allows: the row is created or advanced only when the request
//! conforms, and the database applies the condition and the update atomically.

use super::super::pool::{DbPool, DbResult};

/// One request charged to a caller's bucket. Times are wall-clock microseconds since the Unix epoch.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Charge<'a> {
    pub caller_key: &'a str,
    pub now: i64,
    /// The spacing between requests at the steady rate.
    pub interval: i64,
    /// `now + interval`: the arrival time of an idle bucket after this request.
    pub fresh_arrival: i64,
    /// `now` plus the burst tolerance: the latest arrival time at which the request still conforms.
    pub limit: i64,
}

/// Charge one request. Returns the bucket's arrival time after the request when it conforms, or `None` when the
/// bucket is full and nothing changed.
pub(crate) async fn charge(pool: &DbPool, charge: Charge<'_>) -> DbResult<Option<i64>> {
    // A bucket whose arrival time has passed is idle: the request starts it again from now.
    sqlx::query_scalar(
        "INSERT INTO rate_limit_buckets (caller_key, arrival_at_us) VALUES ($1, $2) \
         ON CONFLICT (caller_key) DO UPDATE SET arrival_at_us = CASE \
             WHEN rate_limit_buckets.arrival_at_us > $3 THEN rate_limit_buckets.arrival_at_us + $4 \
             ELSE excluded.arrival_at_us END \
         WHERE rate_limit_buckets.arrival_at_us <= $5 \
         RETURNING arrival_at_us",
    )
    .bind(charge.caller_key)
    .bind(charge.fresh_arrival)
    .bind(charge.now)
    .bind(charge.interval)
    .bind(charge.limit)
    .fetch_optional(pool)
    .await
}

/// The bucket's arrival time, if it has a row.
pub(crate) async fn arrival(pool: &DbPool, caller_key: &str) -> DbResult<Option<i64>> {
    sqlx::query_scalar("SELECT arrival_at_us FROM rate_limit_buckets WHERE caller_key = $1")
        .bind(caller_key)
        .fetch_optional(pool)
        .await
}

/// Delete the buckets that were full again by `before`. Returns how many were deleted.
pub(crate) async fn prune(pool: &DbPool, before: i64) -> DbResult<u64> {
    Ok(sqlx::query("DELETE FROM rate_limit_buckets WHERE arrival_at_us <= $1")
        .bind(before)
        .execute(pool)
        .await?
        .rows_affected())
}
