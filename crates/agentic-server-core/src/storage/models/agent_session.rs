//! Portable SQL operations for managed session resources and public history.

use crate::storage::pool::{DbPool, DbResult};

#[derive(Debug, sqlx::FromRow)]
pub struct AgentSession {
    pub id: String,
    pub tenant_id: String,
    pub conversation_id: Option<String>,
    pub created_at: i64,
    pub revision: i64,
    pub deleted: i64,
    pub snapshot: String,
}

#[derive(Debug, sqlx::FromRow)]
pub struct AgentSessionTurn {
    pub snapshot: String,
}

#[derive(Debug, sqlx::FromRow)]
pub struct AgentSessionItem {
    pub id: String,
    pub turn_id: String,
    pub failed: i64,
    pub tool_error: Option<String>,
}

pub(crate) async fn create(
    pool: &DbPool,
    id: &str,
    tenant: &str,
    conversation: &str,
    created: i64,
    snapshot: &str,
) -> DbResult<()> {
    sqlx::query(
        "INSERT INTO agent_sessions (id, tenant_id, conversation_id, created_at, snapshot) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(tenant)
    .bind(conversation)
    .bind(created)
    .bind(snapshot)
    .execute(pool)
    .await?;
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

pub(crate) async fn update(pool: &DbPool, id: &str, tenant: &str, revision: i64, snapshot: &str) -> DbResult<bool> {
    let changed = sqlx::query("UPDATE agent_sessions SET snapshot = $1, revision = revision + 1 WHERE id = $2 AND tenant_id = $3 AND revision = $4 AND deleted = 0")
        .bind(snapshot).bind(id).bind(tenant).bind(revision).execute(pool).await?;
    Ok(changed.rows_affected() == 1)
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

pub(crate) async fn write_turn(pool: &DbPool, id: &str, session: &str, created: i64, snapshot: &str) -> DbResult<()> {
    sqlx::query("INSERT INTO agent_session_turns (id, session_id, created_at, snapshot) VALUES ($1, $2, $3, $4) ON CONFLICT (id) DO UPDATE SET snapshot = excluded.snapshot")
        .bind(id).bind(session).bind(created).bind(snapshot).execute(pool).await?;
    Ok(())
}

pub(crate) async fn turns(pool: &DbPool, session: &str) -> DbResult<Vec<AgentSessionTurn>> {
    sqlx::query_as("SELECT snapshot FROM agent_session_turns WHERE session_id = $1 ORDER BY created_at, id")
        .bind(session)
        .fetch_all(pool)
        .await
}

pub(crate) async fn write_item(pool: &DbPool, id: &str, session: &str, turn: &str, published: bool) -> DbResult<()> {
    sqlx::query("INSERT INTO agent_session_items (id, session_id, turn_id, seq, published) SELECT $1, $2, $3, COALESCE(MAX(seq), -1) + 1, $4 FROM agent_session_items WHERE session_id = $2 ON CONFLICT (id) DO UPDATE SET published = excluded.published")
        .bind(id).bind(session).bind(turn).bind(i64::from(published)).execute(pool).await?;
    Ok(())
}

pub(crate) async fn items(pool: &DbPool, session: &str, include_pending: bool) -> DbResult<Vec<AgentSessionItem>> {
    sqlx::query_as(
        "SELECT id, turn_id, failed, tool_error FROM agent_session_items WHERE session_id = $1 AND (published = 1 OR $2 = 1) ORDER BY seq",
    )
    .bind(session)
    .bind(i64::from(include_pending))
    .fetch_all(pool)
    .await
}

pub(crate) async fn mark_failed(pool: &DbPool, id: &str, error: Option<&str>) -> DbResult<()> {
    sqlx::query("UPDATE agent_session_items SET failed = 1, tool_error = $1 WHERE id = $2")
        .bind(error)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub(crate) async fn publish_turn_items(pool: &DbPool, turn: &str) -> DbResult<()> {
    sqlx::query("UPDATE agent_session_items SET published = 1 WHERE turn_id = $1")
        .bind(turn)
        .execute(pool)
        .await?;
    Ok(())
}
