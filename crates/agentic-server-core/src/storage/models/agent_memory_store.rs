//! Portable SQL operations for memory stores.

use crate::storage::pool::{DbPool, DbResult};

#[derive(Debug, sqlx::FromRow)]
pub struct AgentMemoryStore {
    pub id: String,
    pub tenant_id: String,
    pub created_at: i64,
    pub name: Option<String>,
    pub metadata: Option<String>,
}

pub(crate) async fn create(pool: &DbPool, row: &AgentMemoryStore) -> DbResult<()> {
    sqlx::query(
        "INSERT INTO agent_memory_stores (id, tenant_id, created_at, name, metadata) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&row.id)
    .bind(&row.tenant_id)
    .bind(row.created_at)
    .bind(&row.name)
    .bind(&row.metadata)
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) async fn get(pool: &DbPool, id: &str, tenant: &str) -> DbResult<Option<AgentMemoryStore>> {
    sqlx::query_as("SELECT * FROM agent_memory_stores WHERE id = $1 AND tenant_id = $2")
        .bind(id)
        .bind(tenant)
        .fetch_optional(pool)
        .await
}

/// Up to `limit` stores of `tenant` with an ID after `after`, in creation order.
pub(crate) async fn list(pool: &DbPool, tenant: &str, after: &str, limit: i64) -> DbResult<Vec<AgentMemoryStore>> {
    sqlx::query_as("SELECT * FROM agent_memory_stores WHERE tenant_id = $1 AND id > $2 ORDER BY id LIMIT $3")
        .bind(tenant)
        .bind(after)
        .bind(limit)
        .fetch_all(pool)
        .await
}

/// Sets the given columns in one statement, so two updates of different fields both last.
pub(crate) async fn update(
    pool: &DbPool,
    id: &str,
    tenant: &str,
    name: Option<&str>,
    metadata: Option<&str>,
) -> DbResult<bool> {
    let changed = sqlx::query(
        "UPDATE agent_memory_stores SET name = COALESCE($1, name), metadata = COALESCE($2, metadata) \
         WHERE id = $3 AND tenant_id = $4",
    )
    .bind(name)
    .bind(metadata)
    .bind(id)
    .bind(tenant)
    .execute(pool)
    .await?;
    Ok(changed.rows_affected() == 1)
}
