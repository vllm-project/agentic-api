//! Store metadata and membership use agent records; client-facing content stays in the shared item table.

use super::AgentSession;
use crate::storage::models::item::Item;
use crate::storage::pool::{DbPool, DbResult, DbTransaction};
use crate::storage::types::agent_session::AgentRecordType;
use futures::Stream;

pub(crate) async fn insert(tx: &mut DbTransaction<'_>, row: &AgentSession) -> DbResult<()> {
    sqlx::query("INSERT INTO agent_sessions (id, tenant_id, created_at, metadata, record_type, store_name, store_members) VALUES ($1, $2, $3, $4, $5, $6, $7)")
        .bind(&row.id).bind(&row.tenant_id).bind(row.created_at).bind(&row.metadata)
        .bind(row.record_type.as_str()).bind(&row.store_name).bind(&row.store_members).execute(&mut **tx).await?;
    Ok(())
}

pub(crate) async fn get(
    pool: &DbPool,
    kind: AgentRecordType,
    tenant: &str,
    id: &str,
) -> DbResult<Option<AgentSession>> {
    sqlx::query_as("SELECT * FROM agent_sessions WHERE tenant_id = $1 AND id = $2 AND record_type = $3 AND deleted = 0")
        .bind(tenant)
        .bind(id)
        .bind(kind.as_str())
        .fetch_optional(pool)
        .await
}

pub(crate) async fn update(
    pool: &DbPool,
    kind: AgentRecordType,
    tenant: &str,
    id: &str,
    name: Option<&str>,
    metadata: Option<&str>,
) -> DbResult<Option<AgentSession>> {
    sqlx::query_as("UPDATE agent_sessions SET store_name = COALESCE($1, store_name), metadata = COALESCE($2, metadata), revision = revision + 1 WHERE tenant_id = $3 AND id = $4 AND record_type = $5 AND deleted = 0 RETURNING *")
        .bind(name).bind(metadata).bind(tenant).bind(id).bind(kind.as_str()).fetch_optional(pool).await
}

pub(crate) async fn delete(pool: &DbPool, tenant: &str, id: &str) -> DbResult<bool> {
    let result =
        sqlx::query("DELETE FROM agent_sessions WHERE tenant_id = $1 AND id = $2 AND record_type = 'history_store'")
            .bind(tenant)
            .bind(id)
            .execute(pool)
            .await?;
    Ok(result.rows_affected() == 1)
}

/// `OpenAI` lists history stores from the newest on and memory stores from the oldest on.
pub(crate) async fn list(
    pool: &DbPool,
    kind: AgentRecordType,
    tenant: &str,
    boundary: Option<&str>,
    limit: i64,
) -> DbResult<Vec<AgentSession>> {
    let (beyond, order) = if kind == AgentRecordType::MemoryStore {
        (">", "ASC")
    } else {
        ("<", "DESC")
    };
    let sql = format!(
        "SELECT * FROM agent_sessions WHERE tenant_id = $1 AND record_type = $2 AND deleted = 0 AND (CAST($3 AS TEXT) IS NULL OR id {beyond} $3) ORDER BY id {order} LIMIT $4"
    );
    sqlx::query_as(&sql)
        .bind(tenant)
        .bind(kind.as_str())
        .bind(boundary)
        .bind(limit)
        .fetch_all(pool)
        .await
}

/// Lock the store before decoding and changing its membership, including concurrent enrollments.
pub(crate) async fn lock(
    tx: &mut DbTransaction<'_>,
    kind: AgentRecordType,
    tenant: &str,
    id: &str,
) -> DbResult<Option<AgentSession>> {
    sqlx::query_as("UPDATE agent_sessions SET revision = revision WHERE tenant_id = $1 AND id = $2 AND record_type = $3 AND deleted = 0 RETURNING *")
        .bind(tenant).bind(id).bind(kind.as_str()).fetch_optional(&mut **tx).await
}

pub(crate) async fn set_members(tx: &mut DbTransaction<'_>, tenant: &str, id: &str, members: &str) -> DbResult<()> {
    sqlx::query("UPDATE agent_sessions SET store_members = $1, revision = revision + 1 WHERE tenant_id = $2 AND id = $3 AND record_type = 'history_store'")
        .bind(members).bind(tenant).bind(id).execute(&mut **tx).await?;
    Ok(())
}

pub(crate) async fn discard(tx: &mut DbTransaction<'_>, kind: AgentRecordType, tenant: &str, id: &str) -> DbResult<()> {
    sqlx::query("DELETE FROM agent_sessions WHERE tenant_id = $1 AND id = $2 AND record_type = $3")
        .bind(tenant)
        .bind(id)
        .bind(kind.as_str())
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Membership is authorized by the store before this query. Recheck the live source and turn visibility.
pub(crate) fn messages<'a>(
    pool: &'a DbPool,
    tenant: &'a str,
    session: &'a str,
) -> impl Stream<Item = DbResult<Item>> + Unpin + 'a {
    sqlx::query_as("SELECT i.* FROM items i JOIN agent_sessions s ON s.id = i.session_id AND s.tenant_id = i.tenant_id JOIN agent_session_turns t ON t.id = i.turn_id AND t.session_id = s.id WHERE s.tenant_id = $1 AND s.id = $2 AND s.record_type = 'session' AND s.deleted = 0 AND i.session_visibility = 'published' AND t.history_enabled = 1 AND t.subagent_id IS NULL ORDER BY i.seq")
        .bind(tenant).bind(session).fetch(pool)
}

/// Fetch a bounded membership page in one query, retaining tombstones for cursor advancement.
pub(crate) async fn members(pool: &DbPool, tenant: &str, ids: &[&str]) -> DbResult<Vec<AgentSession>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = (2..=ids.len() + 1)
        .map(|index| format!("${index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT * FROM agent_sessions WHERE record_type = 'session' AND tenant_id = $1 AND id IN ({placeholders}) ORDER BY id DESC"
    );
    let mut query = sqlx::query_as(&sql).bind(tenant);
    for id in ids {
        query = query.bind(id);
    }
    query.fetch_all(pool).await
}
