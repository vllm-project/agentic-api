//! Durable input admission and idempotency for managed sessions.

use super::agent_session::{self, AgentSession, AgentSessionTurn};
use super::background::Claim;
use crate::storage::pool::{DbPool, DbResult, DbTransaction};
use crate::storage::types::agent_session::Admission;
use sqlx::{Any, Executor};

#[derive(Debug, sqlx::FromRow)]
pub struct AgentSessionRequest {
    pub id: String,
    pub payload: Option<String>,
    pub cancel_turn_id: Option<String>,
}

pub struct RequestAdmission<'a> {
    pub id: &'a str,
    pub state: &'a AgentSession,
    pub key: &'a str,
    pub payload: Option<&'a str>,
    pub cancel: bool,
    pub turn: Option<&'a AgentSessionTurn>,
    pub claim: Claim<'a>,
}

pub(crate) async fn admit(pool: &DbPool, request: RequestAdmission<'_>) -> DbResult<Admission> {
    let mut tx = pool.begin().await?;
    // The parent write serializes admissions and terminal transitions on both backends.
    let owner =
        sqlx::query("UPDATE agent_sessions SET revision = revision WHERE id = $1 AND tenant_id = $2 AND deleted = 0")
            .bind(&request.state.id)
            .bind(&request.state.tenant_id)
            .execute(&mut *tx)
            .await?;
    if owner.rows_affected() == 0 {
        return Ok(Admission::Retry);
    }
    let resumed = agent_session::claim_waiting_in_tx(&mut tx, &request.state.id, request.claim).await?;
    let seen: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM agent_session_requests WHERE session_id = $1 AND request_key = $2")
            .bind(&request.state.id)
            .bind(request.key)
            .fetch_one(&mut *tx)
            .await?;
    if seen != 0 {
        tx.commit().await?;
        return Ok(if resumed {
            Admission::Resumed
        } else {
            Admission::Duplicate
        });
    }
    let (queued, bytes): (i64, i64) = sqlx::query_as("SELECT COUNT(*), COALESCE(SUM(LENGTH(payload)), 0) FROM agent_session_requests WHERE session_id = $1 AND (payload IS NOT NULL OR cancel_turn_id IS NOT NULL)")
        .bind(&request.state.id).fetch_one(&mut *tx).await?;
    if queued >= 128
        || bytes.saturating_add(i64::try_from(request.payload.map_or(0, str::len)).unwrap_or(i64::MAX))
            > 16 * 1024 * 1024
    {
        return Ok(Admission::Full);
    }
    if !agent_session::update_in_tx(&mut tx, request.state).await? {
        return Ok(Admission::Retry);
    }
    if let Some(turn) = request.turn {
        agent_session::write_turn_in_tx(&mut tx, turn).await?;
        agent_session::claim_in_tx(&mut tx, &turn.session_id, request.claim).await?;
    }
    // Capture the active turn while holding the same parent lock as terminal completion.
    let cancel_turn: Option<String> = if request.cancel {
        sqlx::query_scalar("SELECT id FROM agent_session_turns WHERE session_id = $1 AND completed_at IS NULL ORDER BY created_at DESC, id DESC LIMIT 1")
            .bind(&request.state.id).fetch_optional(&mut *tx).await?
    } else {
        None
    };
    sqlx::query("INSERT INTO agent_session_requests (id, session_id, request_key, payload, cancel_turn_id) VALUES ($1, $2, $3, $4, $5)")
        .bind(request.id).bind(&request.state.id).bind(request.key).bind(request.payload).bind(cancel_turn).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(if resumed {
        Admission::Resumed
    } else {
        Admission::Accepted
    })
}

pub(crate) async fn pending<'e, E>(executor: E, session: &str) -> DbResult<Vec<AgentSessionRequest>>
where
    E: Executor<'e, Database = Any>,
{
    sqlx::query_as("SELECT id, payload, cancel_turn_id FROM agent_session_requests WHERE session_id = $1 AND (payload IS NOT NULL OR cancel_turn_id IS NOT NULL) ORDER BY id LIMIT 128")
        .bind(session).fetch_all(executor).await
}

pub(crate) async fn set_payload_in_tx(tx: &mut DbTransaction<'_>, id: &str, payload: Option<&str>) -> DbResult<()> {
    sqlx::query("UPDATE agent_session_requests SET payload = $1 WHERE id = $2")
        .bind(payload)
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(crate) async fn acknowledge(pool: &DbPool, id: &str, owner: &str) -> DbResult<()> {
    let updated = sqlx::query("UPDATE agent_session_requests SET payload = NULL, cancel_turn_id = NULL WHERE id = $1 AND EXISTS (SELECT 1 FROM agent_sessions WHERE agent_sessions.id = agent_session_requests.session_id AND execution_owner = $2 AND lease_expires_at >= $3 AND deleted = 0)")
        .bind(id)
        .bind(owner)
        .bind(chrono::Utc::now().timestamp_millis())
        .execute(pool)
        .await?;
    if updated.rows_affected() != 1 {
        return Err(sqlx::Error::RowNotFound);
    }
    Ok(())
}

pub(crate) async fn cancel_requested(pool: &DbPool, session: &str, turn: &str) -> DbResult<bool> {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM agent_session_requests WHERE session_id = $1 AND cancel_turn_id = $2")
            .bind(session)
            .bind(turn)
            .fetch_one(pool)
            .await?;
    Ok(count != 0)
}

pub(crate) struct TurnCompletion<'a> {
    pub state: &'a AgentSession,
    pub turn: &'a AgentSessionTurn,
    pub require_empty: bool,
    pub owner: &'a str,
}

/// The caller commits together with typed queue cleanup, or rolls back on false/error.
pub(crate) async fn finish_in_tx(tx: &mut DbTransaction<'_>, completion: TurnCompletion<'_>) -> DbResult<bool> {
    agent_session::hold_execution_in_tx(tx, &completion.state.id, &completion.turn.id, completion.owner).await?;
    // Lock and compare revision before observing pending input. Admission takes this same lock.
    if !agent_session::update_in_tx(tx, completion.state).await? {
        return Ok(false);
    }
    if completion.require_empty {
        let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_session_requests WHERE session_id = $1 AND (payload IS NOT NULL OR cancel_turn_id IS NOT NULL)")
            .bind(&completion.state.id).fetch_one(&mut **tx).await?;
        if pending != 0 {
            return Ok(false);
        }
    }
    sqlx::query(
        "UPDATE agent_session_requests SET cancel_turn_id = NULL WHERE session_id = $1 AND cancel_turn_id = $2",
    )
    .bind(&completion.state.id)
    .bind(&completion.turn.id)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE items SET session_visibility = 'published' WHERE turn_id = $1 AND session_visibility = 'pending'",
    )
    .bind(&completion.turn.id)
    .execute(&mut **tx)
    .await?;
    agent_session::write_turn_in_tx(tx, completion.turn).await?;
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
