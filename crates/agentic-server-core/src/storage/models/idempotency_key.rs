//! Database operations for `Idempotency-Key` records and their token-fenced leases.

use crate::storage::DbPool;
use crate::storage::types::idempotency_key::IdempotencyKeyState;
use crate::types::idempotency::{IdempotencyScope, RequestHash};

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct IdempotencyKey {
    pub request_hash: String,
    #[sqlx(try_from = "String")]
    pub state: IdempotencyKeyState,
    pub response_id: Option<String>,
}

/// A claim that names the lease it holds and when the record expires.
pub(crate) struct Claim<'a> {
    pub scope: &'a IdempotencyScope,
    pub request: &'a RequestHash,
    pub token: &'a str,
    pub now: i64,
    pub lease_until: i64,
    pub expires_at: i64,
}

pub(crate) async fn insert(pool: &DbPool, claim: &Claim<'_>) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "INSERT INTO idempotency_keys (key_hash, request_hash, state, lease_token, lease_until, expires_at) \
        VALUES ($1, $2, 'in_flight', $3, $4, $5) ON CONFLICT (key_hash) DO NOTHING",
    )
    .bind(claim.scope.as_str())
    .bind(claim.request.as_str())
    .bind(claim.token)
    .bind(claim.lease_until)
    .bind(claim.expires_at)
    .execute(pool)
    .await?
    .rows_affected())
}

/// Take over an expired record, or the abandoned claim of the same request.
pub(crate) async fn take_over(pool: &DbPool, claim: &Claim<'_>) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE idempotency_keys SET request_hash = $1, state = 'in_flight', lease_token = $2, lease_until = $3, \
        response_id = NULL, expires_at = $4 \
        WHERE key_hash = $5 AND (state <> 'in_flight' OR lease_until <= $6) \
        AND (expires_at <= $6 OR (state = 'in_flight' AND request_hash = $1))",
    )
    .bind(claim.request.as_str())
    .bind(claim.token)
    .bind(claim.lease_until)
    .bind(claim.expires_at)
    .bind(claim.scope.as_str())
    .bind(claim.now)
    .execute(pool)
    .await?
    .rows_affected())
}

pub(crate) async fn load(
    pool: &DbPool,
    scope: &IdempotencyScope,
    now: i64,
) -> Result<Option<IdempotencyKey>, sqlx::Error> {
    sqlx::query_as(
        "SELECT request_hash, state, response_id FROM idempotency_keys \
        WHERE key_hash = $1 AND (expires_at > $2 OR (state = 'in_flight' AND lease_until > $2))",
    )
    .bind(scope.as_str())
    .bind(now)
    .fetch_optional(pool)
    .await
}

pub(crate) async fn complete(
    pool: &DbPool,
    scope: &IdempotencyScope,
    token: &str,
    response_id: Option<&str>,
    expires_at: i64,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE idempotency_keys SET state = 'completed', lease_token = NULL, lease_until = 0, response_id = $1, \
        expires_at = $2 WHERE key_hash = $3 AND lease_token = $4 AND state = 'in_flight'",
    )
    .bind(response_id)
    .bind(expires_at)
    .bind(scope.as_str())
    .bind(token)
    .execute(pool)
    .await?
    .rows_affected())
}

pub(crate) async fn renew(
    pool: &DbPool,
    scope: &IdempotencyScope,
    token: &str,
    now: i64,
    until: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE idempotency_keys SET lease_until = $1 WHERE key_hash = $2 AND lease_token = $3 \
        AND state = 'in_flight' AND lease_until > $4",
    )
    .bind(until)
    .bind(scope.as_str())
    .bind(token)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) async fn release(pool: &DbPool, scope: &IdempotencyScope, token: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM idempotency_keys WHERE key_hash = $1 AND lease_token = $2 AND state = 'in_flight'")
        .bind(scope.as_str())
        .bind(token)
        .execute(pool)
        .await?;
    Ok(())
}

pub(crate) async fn expire(pool: &DbPool, now: i64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM idempotency_keys WHERE expires_at <= $1 AND (state <> 'in_flight' OR lease_until <= $1)")
        .bind(now)
        .execute(pool)
        .await?;
    Ok(())
}
