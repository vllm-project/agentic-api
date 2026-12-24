//! Tenant-scoped history membership. Only public, published session items are readable.

use super::agent_session::AgentSession;
use super::item::Item;
use crate::storage::pool::{DbPool, DbResult, DbTransaction};
use futures::Stream;

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoreRow {
    pub id: String,
    pub created_at: i64,
    pub name: Option<String>,
    pub metadata: Option<String>,
}

pub(crate) async fn insert(tx: &mut DbTransaction<'_>, tenant: &str, row: &StoreRow) -> DbResult<()> {
    sqlx::query("INSERT INTO agent_history_stores (tenant_id, id, created_at, name, metadata) VALUES ($1,$2,$3,$4,$5)")
        .bind(tenant)
        .bind(&row.id)
        .bind(row.created_at)
        .bind(&row.name)
        .bind(&row.metadata)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(crate) async fn get(pool: &DbPool, tenant: &str, id: &str) -> DbResult<Option<StoreRow>> {
    sqlx::query_as("SELECT * FROM agent_history_stores WHERE tenant_id = $1 AND id = $2")
        .bind(tenant)
        .bind(id)
        .fetch_optional(pool)
        .await
}

pub(crate) async fn update(
    pool: &DbPool,
    tenant: &str,
    id: &str,
    name: Option<&str>,
    metadata: Option<&str>,
) -> DbResult<Option<StoreRow>> {
    sqlx::query_as(
        "UPDATE agent_history_stores SET name = COALESCE($1, name), metadata = COALESCE($2, metadata) \
         WHERE tenant_id = $3 AND id = $4 RETURNING id, created_at, name, metadata",
    )
    .bind(name)
    .bind(metadata)
    .bind(tenant)
    .bind(id)
    .fetch_optional(pool)
    .await
}

pub(crate) async fn delete(pool: &DbPool, tenant: &str, id: &str) -> DbResult<bool> {
    let result = sqlx::query("DELETE FROM agent_history_stores WHERE tenant_id = $1 AND id = $2")
        .bind(tenant)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() == 1)
}

pub(crate) async fn list(pool: &DbPool, tenant: &str, before: Option<&str>, limit: i64) -> DbResult<Vec<StoreRow>> {
    sqlx::query_as(
        "SELECT * FROM agent_history_stores WHERE tenant_id = $1 AND (CAST($2 AS TEXT) IS NULL OR id < $2) \
         ORDER BY id DESC LIMIT $3",
    )
    .bind(tenant)
    .bind(before)
    .bind(limit)
    .fetch_all(pool)
    .await
}

pub(crate) async fn members(
    pool: &DbPool,
    tenant: &str,
    store: &str,
    before: Option<&str>,
    limit: i64,
) -> DbResult<Vec<AgentSession>> {
    sqlx::query_as(
        "SELECT s.* FROM agent_history_store_sessions m \
         JOIN agent_sessions s ON s.tenant_id = m.tenant_id AND s.id = m.session_id \
         WHERE m.tenant_id = $1 AND m.store_id = $2 AND (CAST($3 AS TEXT) IS NULL OR m.session_id < $3) \
         ORDER BY m.session_id DESC LIMIT $4",
    )
    .bind(tenant)
    .bind(store)
    .bind(before)
    .bind(limit)
    .fetch_all(pool)
    .await
}

pub(crate) async fn enroll(tx: &mut DbTransaction<'_>, tenant: &str, session: &str, store: &str) -> DbResult<bool> {
    let result = sqlx::query(
        "INSERT INTO agent_history_store_sessions (tenant_id, store_id, session_id) \
         SELECT tenant_id, id, $3 FROM agent_history_stores WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant)
    .bind(store)
    .bind(session)
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected() == 1)
}

pub(crate) async fn detach(tx: &mut DbTransaction<'_>, tenant: &str, session: &str) -> DbResult<()> {
    sqlx::query("DELETE FROM agent_history_store_sessions WHERE tenant_id = $1 AND session_id = $2")
        .bind(tenant)
        .bind(session)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Recheck both ends on every read. A live turn loses access as soon as membership is revoked.
/// Stream the canonical rows so a selective text search never materializes a full transcript.
pub(crate) fn messages<'a>(
    pool: &'a DbPool,
    tenant: &'a str,
    caller: &'a str,
    store: &'a str,
    session: Option<&'a str>,
    item: Option<&'a str>,
) -> impl Stream<Item = DbResult<Item>> + Unpin + 'a {
    sqlx::query_as(
        "SELECT i.* FROM agent_history_store_sessions m \
         JOIN agent_sessions s ON s.tenant_id = m.tenant_id AND s.id = m.session_id AND s.deleted = 0 \
         JOIN items i ON i.tenant_id = m.tenant_id AND i.session_id = m.session_id \
         WHERE m.tenant_id = $1 AND m.store_id = $2 AND i.session_visibility = 'published' \
         AND EXISTS (SELECT 1 FROM agent_history_store_sessions a \
             JOIN agent_sessions c ON c.tenant_id = a.tenant_id AND c.id = a.session_id AND c.deleted = 0 \
             WHERE a.tenant_id = m.tenant_id AND a.store_id = m.store_id AND a.session_id = $3) \
         AND (CAST($4 AS TEXT) IS NULL OR m.session_id = $4) \
         AND (CAST($5 AS TEXT) IS NULL OR i.public_id = $5) ORDER BY m.session_id DESC, i.seq DESC",
    )
    .bind(tenant)
    .bind(store)
    .bind(caller)
    .bind(session)
    .bind(item)
    .fetch(pool)
}

/// A worker failed to start. Preserve the store if another session has joined in the meantime.
pub(crate) async fn discard_unused(tx: &mut DbTransaction<'_>, tenant: &str, store: &str) -> DbResult<()> {
    sqlx::query(
        "DELETE FROM agent_history_stores WHERE tenant_id = $1 AND id = $2 \
         AND NOT EXISTS (SELECT 1 FROM agent_history_store_sessions WHERE tenant_id = $1 AND store_id = $2)",
    )
    .bind(tenant)
    .bind(store)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
