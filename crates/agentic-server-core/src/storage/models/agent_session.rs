//! Portable SQL operations for managed session resources and public history.

use super::item::Item;
use crate::storage::pool::{DbPool, DbResult, DbTransaction};

#[derive(Debug, sqlx::FromRow)]
pub struct AgentSession {
    pub id: String,
    pub tenant_id: String,
    pub created_at: i64,
    pub revision: i64,
    pub deleted: i64,
    pub agent_id: String,
    pub agent_settings: String,
    pub last_active_at: i64,
    pub status: String,
    pub metadata: String,
    pub required_actions: String,
    pub error: Option<String>,
    pub usage: Option<String>,
}

#[derive(Debug, sqlx::FromRow)]
pub struct AgentSessionTurn {
    pub id: String,
    pub session_id: String,
    pub agent_id: String,
    pub created_at: i64,
    pub status: String,
    pub started_at: Option<i64>,
    pub completed_at: Option<i64>,
    pub error: Option<String>,
    pub usage: Option<String>,
    pub execution_metadata: Option<String>,
}

pub(crate) async fn create_in_tx(tx: &mut DbTransaction<'_>, row: &AgentSession) -> DbResult<()> {
    sqlx::query("INSERT INTO agent_sessions (id, tenant_id, created_at, agent_id, agent_settings, last_active_at, status, metadata, required_actions, error, usage) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)")
        .bind(&row.id)
        .bind(&row.tenant_id)
        .bind(row.created_at)
        .bind(&row.agent_id)
        .bind(&row.agent_settings)
        .bind(row.last_active_at)
        .bind(&row.status)
        .bind(&row.metadata)
        .bind(&row.required_actions)
        .bind(&row.error)
        .bind(&row.usage)
        .execute(&mut **tx).await?;
    Ok(())
}

pub(crate) async fn get(pool: &DbPool, id: &str, tenant: &str) -> DbResult<Option<AgentSession>> {
    sqlx::query_as("SELECT * FROM agent_sessions WHERE id = $1 AND tenant_id = $2")
        .bind(id)
        .bind(tenant)
        .fetch_optional(pool)
        .await
}

pub(crate) async fn list(pool: &DbPool, tenant: &str) -> DbResult<Vec<AgentSession>> {
    sqlx::query_as("SELECT * FROM agent_sessions WHERE tenant_id = $1 AND deleted = 0 ORDER BY created_at, id")
        .bind(tenant)
        .fetch_all(pool)
        .await
}

pub(crate) async fn update_in_tx(tx: &mut DbTransaction<'_>, row: &AgentSession) -> DbResult<bool> {
    let changed = sqlx::query("UPDATE agent_sessions SET agent_id = $1, agent_settings = $2, last_active_at = $3, status = $4, metadata = $5, required_actions = $6, error = $7, usage = $8, revision = revision + 1 WHERE id = $9 AND tenant_id = $10 AND revision = $11 AND deleted = 0")
        .bind(&row.agent_id)
        .bind(&row.agent_settings)
        .bind(row.last_active_at)
        .bind(&row.status)
        .bind(&row.metadata)
        .bind(&row.required_actions)
        .bind(&row.error)
        .bind(&row.usage)
        .bind(&row.id).bind(&row.tenant_id).bind(row.revision).execute(&mut **tx).await?;
    Ok(changed.rows_affected() == 1)
}

#[cfg(test)]
pub(crate) async fn discard(pool: &DbPool, id: &str, tenant: &str) -> DbResult<()> {
    let mut tx = pool.begin().await?;
    discard_in_tx(&mut tx, id, tenant).await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn discard_in_tx(tx: &mut DbTransaction<'_>, id: &str, tenant: &str) -> DbResult<()> {
    sqlx::query("DELETE FROM items WHERE session_id = $1 AND EXISTS (SELECT 1 FROM agent_sessions WHERE id = $1 AND tenant_id = $2)")
        .bind(id).bind(tenant).execute(&mut **tx).await?;
    sqlx::query("DELETE FROM agent_sessions WHERE id = $1 AND tenant_id = $2")
        .bind(id)
        .bind(tenant)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(crate) async fn delete(pool: &DbPool, id: &str, tenant: &str) -> DbResult<bool> {
    let mut tx = pool.begin().await?;
    let changed =
        sqlx::query("UPDATE agent_sessions SET deleted = 1, revision = revision + 1 WHERE id = $1 AND tenant_id = $2")
            .bind(id)
            .bind(tenant)
            .execute(&mut *tx)
            .await?;
    if changed.rows_affected() == 0 {
        return Ok(false);
    }
    sqlx::query("DELETE FROM items WHERE session_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM agent_session_turns WHERE session_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM agent_session_requests WHERE session_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

pub(crate) async fn write_turn_in_tx(tx: &mut DbTransaction<'_>, row: &AgentSessionTurn) -> DbResult<()> {
    sqlx::query("INSERT INTO agent_session_turns (id, session_id, agent_id, created_at, status, started_at, completed_at, error, usage) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) ON CONFLICT (id) DO UPDATE SET status = excluded.status, started_at = excluded.started_at, completed_at = excluded.completed_at, error = excluded.error, usage = excluded.usage")
        .bind(&row.id)
        .bind(&row.session_id)
        .bind(&row.agent_id)
        .bind(row.created_at)
        .bind(&row.status)
        .bind(row.started_at)
        .bind(row.completed_at)
        .bind(&row.error)
        .bind(&row.usage)
        .execute(&mut **tx).await?;
    Ok(())
}

pub(crate) async fn turns(pool: &DbPool, session: &str) -> DbResult<Vec<AgentSessionTurn>> {
    sqlx::query_as("SELECT * FROM agent_session_turns WHERE session_id = $1 ORDER BY created_at, id")
        .bind(session)
        .fetch_all(pool)
        .await
}

pub(crate) async fn lock_in_tx(tx: &mut DbTransaction<'_>, tenant: &str, session: &str) -> DbResult<bool> {
    let result =
        sqlx::query("UPDATE agent_sessions SET revision = revision WHERE id = $1 AND tenant_id = $2 AND deleted = 0")
            .bind(session)
            .bind(tenant)
            .execute(&mut **tx)
            .await?;
    Ok(result.rows_affected() == 1)
}

pub(crate) async fn history(pool: &DbPool, session: &str) -> DbResult<Option<(Option<String>, Vec<Item>)>> {
    let mut tx = pool.begin().await?;
    // Execution reaches this internal history path only after the mode authorizes its session and turn.
    let owner = sqlx::query("UPDATE agent_sessions SET revision = revision WHERE id = $1 AND deleted = 0")
        .bind(session)
        .execute(&mut *tx)
        .await?;
    if owner.rows_affected() == 0 {
        return Ok(None);
    }
    let metadata = sqlx::query_scalar("SELECT execution_metadata FROM agent_session_turns WHERE session_id = $1 AND execution_metadata IS NOT NULL ORDER BY created_at DESC, id DESC LIMIT 1").bind(session).fetch_optional(&mut *tx).await?;
    let rows = sqlx::query_as("SELECT * FROM items WHERE session_id = $1 ORDER BY seq")
        .bind(session)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some((metadata, rows)))
}

pub(crate) async fn checkpoint_in_tx(tx: &mut DbTransaction<'_>, turn: &str, metadata: &str) -> DbResult<()> {
    sqlx::query("UPDATE agent_session_turns SET execution_metadata = $1 WHERE id = $2")
        .bind(metadata)
        .bind(turn)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Claim a newly admitted turn using the same renewable-owner convention as background Responses.
pub(crate) async fn claim_in_tx(
    tx: &mut DbTransaction<'_>,
    session: &str,
    claim: super::background::Claim<'_>,
) -> DbResult<()> {
    sqlx::query("UPDATE agent_sessions SET execution_owner = $1, lease_expires_at = $2 WHERE id = $3 AND deleted = 0")
        .bind(claim.owner)
        .bind(claim.lease_expires_at)
        .bind(session)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Writes the required actions left after a request's tool results. The caller holds execution of the session in `tx`.
pub(crate) async fn set_required_actions_in_tx(
    tx: &mut DbTransaction<'_>,
    session: &str,
    actions: &str,
) -> DbResult<()> {
    sqlx::query("UPDATE agent_sessions SET required_actions = $1, revision = revision + 1 WHERE id = $2")
        .bind(actions)
        .bind(session)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(crate) async fn hold_execution_in_tx(
    tx: &mut DbTransaction<'_>,
    session: &str,
    turn: &str,
    owner: &str,
) -> DbResult<()> {
    let held = sqlx::query("UPDATE agent_sessions SET execution_owner = execution_owner WHERE id = $1 AND execution_owner = $2 AND lease_expires_at >= $3 AND deleted = 0")
        .bind(session).bind(owner).bind(chrono::Utc::now().timestamp_millis()).execute(&mut **tx).await?;
    if held.rows_affected() != 1 {
        return Err(sqlx::Error::RowNotFound);
    }
    let active: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM agent_session_turns WHERE id = $1 AND session_id = $2 AND completed_at IS NULL",
    )
    .bind(turn)
    .bind(session)
    .fetch_one(&mut **tx)
    .await?;
    if active != 1 {
        return Err(sqlx::Error::RowNotFound);
    }
    Ok(())
}

pub(crate) async fn renew(pool: &DbPool, session: &str, claim: super::background::Claim<'_>) -> DbResult<bool> {
    let updated = sqlx::query("UPDATE agent_sessions SET lease_expires_at = $1 WHERE id = $2 AND execution_owner = $3 AND lease_expires_at >= $4 AND status IN ('in_progress', 'requires_action') AND deleted = 0")
        .bind(claim.lease_expires_at).bind(session).bind(claim.owner).bind(chrono::Utc::now().timestamp_millis()).execute(pool).await?;
    Ok(updated.rows_affected() == 1)
}

/// Hand a stopped owner's lease to recovery or resume without changing the session or its turn.
pub(crate) async fn release(pool: &DbPool, session: &str, owner: &str) -> DbResult<()> {
    sqlx::query("UPDATE agent_sessions SET lease_expires_at = NULL WHERE id = $1 AND execution_owner = $2")
        .bind(session)
        .bind(owner)
        .execute(pool)
        .await?;
    Ok(())
}

pub(crate) async fn needs_resume(pool: &DbPool, tenant: &str, session: &str) -> DbResult<bool> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_sessions WHERE id = $1 AND tenant_id = $2 AND status = 'requires_action' AND deleted = 0 AND (lease_expires_at IS NULL OR lease_expires_at < $3)")
        .bind(session).bind(tenant).bind(chrono::Utc::now().timestamp_millis()).fetch_one(pool).await?;
    Ok(count == 1)
}

pub(crate) async fn claim_waiting_in_tx(
    tx: &mut DbTransaction<'_>,
    session: &str,
    claim: super::background::Claim<'_>,
) -> DbResult<bool> {
    let updated = sqlx::query("UPDATE agent_sessions SET execution_owner = $1, lease_expires_at = $2 WHERE id = $3 AND status = 'requires_action' AND deleted = 0 AND (lease_expires_at IS NULL OR lease_expires_at < $4) AND NOT EXISTS (SELECT 1 FROM agent_session_requests WHERE session_id = $3 AND ((payload IS NOT NULL AND held = 0) OR cancel_turn_id IS NOT NULL))")
        .bind(claim.owner).bind(claim.lease_expires_at).bind(session).bind(chrono::Utc::now().timestamp_millis()).execute(&mut **tx).await?;
    Ok(updated.rows_affected() == 1)
}

pub(crate) async fn lock_interrupted_in_tx(
    tx: &mut DbTransaction<'_>,
    tenant: &str,
    session: &str,
) -> DbResult<Option<AgentSession>> {
    let locked = sqlx::query("UPDATE agent_sessions SET revision = revision WHERE id = $1 AND tenant_id = $2 AND deleted = 0 AND (lease_expires_at IS NULL OR lease_expires_at < $3) AND (status = 'in_progress' OR (status = 'requires_action' AND (EXISTS (SELECT 1 FROM agent_session_turns WHERE session_id = $1 AND completed_at IS NULL AND status <> 'waiting') OR EXISTS (SELECT 1 FROM agent_session_requests WHERE session_id = $1 AND ((payload IS NOT NULL AND held = 0) OR cancel_turn_id IS NOT NULL)) OR required_actions = '[]')))")
        .bind(session).bind(tenant).bind(chrono::Utc::now().timestamp_millis()).execute(&mut **tx).await?;
    if locked.rows_affected() == 0 {
        return Ok(None);
    }
    sqlx::query_as("SELECT * FROM agent_sessions WHERE id = $1")
        .bind(session)
        .fetch_optional(&mut **tx)
        .await
}

pub(crate) async fn active_turn_in_tx(tx: &mut DbTransaction<'_>, session: &str) -> DbResult<AgentSessionTurn> {
    sqlx::query_as("SELECT * FROM agent_session_turns WHERE session_id = $1 AND completed_at IS NULL ORDER BY created_at DESC, id DESC LIMIT 1")
        .bind(session).fetch_one(&mut **tx).await
}

pub(crate) async fn recoverable(pool: &DbPool, after: &str) -> DbResult<Vec<(String, String)>> {
    sqlx::query_as("SELECT tenant_id, id FROM agent_sessions WHERE status IN ('in_progress', 'requires_action') AND deleted = 0 AND (lease_expires_at IS NULL OR lease_expires_at < $1) AND id > $2 ORDER BY id LIMIT 100")
        .bind(chrono::Utc::now().timestamp_millis()).bind(after).fetch_all(pool).await
}

pub(crate) async fn finish_interrupted_in_tx(tx: &mut DbTransaction<'_>, session: &str, turn: &str) -> DbResult<()> {
    sqlx::query("UPDATE agent_session_requests SET payload = CASE WHEN held = 0 THEN NULL ELSE payload END, cancel_turn_id = NULL WHERE session_id = $1")
        .bind(session)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "UPDATE items SET session_visibility = 'published' WHERE turn_id = $1 AND session_visibility = 'pending'",
    )
    .bind(turn)
    .execute(&mut **tx)
    .await?;
    sqlx::query("UPDATE agent_sessions SET execution_owner = NULL, lease_expires_at = NULL WHERE id = $1")
        .bind(session)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
