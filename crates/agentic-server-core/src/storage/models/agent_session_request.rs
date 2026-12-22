//! Durable input admission and idempotency for managed sessions.

use crate::storage::pool::{DbPool, DbResult};

#[derive(Debug, sqlx::FromRow)]
pub struct AgentSessionRequest {
    pub id: String,
    pub payload: String,
}

pub struct RequestAdmission<'a> {
    pub id: &'a str,
    pub session: &'a str,
    pub tenant: &'a str,
    pub revision: i64,
    pub key: &'a str,
    pub payload: Option<&'a str>,
    pub cancel: bool,
    pub snapshot: &'a str,
    pub turn: Option<(&'a str, i64, &'a str)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Admission {
    Accepted,
    Duplicate,
    Retry,
    Full,
}

pub(crate) async fn admit(pool: &DbPool, request: RequestAdmission<'_>) -> DbResult<Admission> {
    let mut tx = pool.begin().await?;
    // The parent write serializes admissions and terminal transitions on both backends.
    let owner =
        sqlx::query("UPDATE agent_sessions SET revision = revision WHERE id = $1 AND tenant_id = $2 AND deleted = 0")
            .bind(request.session)
            .bind(request.tenant)
            .execute(&mut *tx)
            .await?;
    if owner.rows_affected() == 0 {
        return Ok(Admission::Retry);
    }
    let seen: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM agent_session_requests WHERE session_id = $1 AND request_key = $2")
            .bind(request.session)
            .bind(request.key)
            .fetch_one(&mut *tx)
            .await?;
    if seen != 0 {
        return Ok(Admission::Duplicate);
    }
    let (queued, bytes): (i64, i64) = sqlx::query_as("SELECT COUNT(*), COALESCE(SUM(LENGTH(payload)), 0) FROM agent_session_requests WHERE session_id = $1 AND payload IS NOT NULL")
        .bind(request.session).fetch_one(&mut *tx).await?;
    if queued >= 128
        || bytes.saturating_add(i64::try_from(request.payload.map_or(0, str::len)).unwrap_or(i64::MAX))
            > 16 * 1024 * 1024
    {
        return Ok(Admission::Full);
    }
    let changed = sqlx::query("UPDATE agent_sessions SET revision = revision + 1, snapshot = $1 WHERE id = $2 AND tenant_id = $3 AND revision = $4 AND deleted = 0")
        .bind(request.snapshot).bind(request.session).bind(request.tenant).bind(request.revision).execute(&mut *tx).await?;
    if changed.rows_affected() == 0 {
        return Ok(Admission::Retry);
    }
    if let Some((id, created, snapshot)) = request.turn {
        sqlx::query("INSERT INTO agent_session_turns (id, session_id, created_at, snapshot) VALUES ($1, $2, $3, $4)")
            .bind(id)
            .bind(request.session)
            .bind(created)
            .bind(snapshot)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("INSERT INTO agent_session_requests (id, session_id, request_key, payload, cancel_requested) VALUES ($1, $2, $3, $4, $5)")
        .bind(request.id).bind(request.session).bind(request.key).bind(request.payload).bind(i64::from(request.cancel)).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Admission::Accepted)
}

pub(crate) async fn pending(pool: &DbPool, session: &str) -> DbResult<Vec<AgentSessionRequest>> {
    sqlx::query_as("SELECT id, payload FROM agent_session_requests WHERE session_id = $1 AND payload IS NOT NULL ORDER BY id LIMIT 128")
        .bind(session).fetch_all(pool).await
}

pub(crate) async fn acknowledge(pool: &DbPool, id: &str) -> DbResult<()> {
    sqlx::query("UPDATE agent_session_requests SET payload = NULL, cancel_requested = 0 WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub(crate) async fn cancel_requested(pool: &DbPool, session: &str) -> DbResult<bool> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_session_requests WHERE session_id = $1 AND cancel_requested = 1 AND payload IS NOT NULL")
        .bind(session).fetch_one(pool).await?;
    Ok(count != 0)
}

pub(crate) struct TurnCompletion<'a> {
    pub session: &'a str,
    pub tenant: &'a str,
    pub revision: i64,
    pub snapshot: &'a str,
    pub turn_id: &'a str,
    pub turn_snapshot: &'a str,
}

pub(crate) async fn finish_if_empty(pool: &DbPool, completion: TurnCompletion<'_>) -> DbResult<bool> {
    let mut tx = pool.begin().await?;
    let result = sqlx::query("UPDATE agent_sessions SET snapshot = $1, revision = revision + 1 WHERE id = $2 AND tenant_id = $3 AND revision = $4 AND deleted = 0 AND NOT EXISTS (SELECT 1 FROM agent_session_requests WHERE session_id = $2 AND payload IS NOT NULL)")
        .bind(completion.snapshot).bind(completion.session).bind(completion.tenant).bind(completion.revision).execute(&mut *tx).await?;
    if result.rows_affected() == 0 {
        return Ok(false);
    }
    sqlx::query("UPDATE agent_session_items SET published = 1 WHERE turn_id = $1")
        .bind(completion.turn_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE agent_session_turns SET snapshot = $1 WHERE id = $2")
        .bind(completion.turn_snapshot)
        .bind(completion.turn_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

pub(crate) async fn admitted(pool: &DbPool, session: &str, key: &str) -> DbResult<bool> {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM agent_session_requests WHERE session_id = $1 AND request_key = $2")
            .bind(session)
            .bind(key)
            .fetch_one(pool)
            .await?;
    Ok(count != 0)
}

#[cfg(test)]
mod tests;
