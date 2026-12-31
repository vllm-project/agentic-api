//! A memory note is an item that its store owns. Each write is one statement, so one of two racing writers loses.

use crate::storage::models::item::Item;
use crate::storage::pool::{DbPool, DbResult};

/// Insert the note, or bring back the deleted one with the same ID as the next revision. A live note stays as it is.
pub(crate) async fn create(pool: &DbPool, row: &Item) -> DbResult<Option<Item>> {
    sqlx::query_as("INSERT INTO items (id, public_id, metadata, data, created_at, tenant_id, session_id, note_path, note_revision) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 1) ON CONFLICT (id) DO UPDATE SET metadata = excluded.metadata, data = excluded.data, note_path = excluded.note_path, note_revision = items.note_revision + 1 WHERE items.note_path IS NULL RETURNING *")
        .bind(&row.id).bind(&row.public_id).bind(&row.metadata).bind(&row.data).bind(row.created_at)
        .bind(&row.tenant_id).bind(&row.session_id).bind(&row.note_path).fetch_optional(pool).await
}

/// Fetch a note, also after its deletion. A deleted note has no path.
pub(crate) async fn get(pool: &DbPool, tenant: &str, store: &str, id: &str) -> DbResult<Option<Item>> {
    sqlx::query_as(
        "SELECT * FROM items WHERE id = $1 AND session_id = $2 AND tenant_id = $3 AND note_revision IS NOT NULL",
    )
    .bind(id)
    .bind(store)
    .bind(tenant)
    .fetch_optional(pool)
    .await
}

/// `OpenAI` lists notes in the order of their IDs, whatever `order` a request asks for.
pub(crate) async fn list(pool: &DbPool, tenant: &str, store: &str, after: &str, limit: i64) -> DbResult<Vec<Item>> {
    sqlx::query_as("SELECT * FROM items WHERE session_id = $1 AND tenant_id = $2 AND note_path IS NOT NULL AND id > $3 ORDER BY id LIMIT $4")
        .bind(store).bind(tenant).bind(after).bind(limit).fetch_all(pool).await
}

/// Write the content if the note is live and still has the `expected` revision.
pub(crate) async fn update(pool: &DbPool, row: &Item, expected: i64) -> DbResult<Option<Item>> {
    sqlx::query_as("UPDATE items SET data = $1, metadata = $2, note_revision = note_revision + 1 WHERE id = $3 AND session_id = $4 AND tenant_id = $5 AND note_path IS NOT NULL AND note_revision = $6 RETURNING *")
        .bind(&row.data).bind(&row.metadata).bind(&row.id).bind(&row.session_id).bind(&row.tenant_id)
        .bind(expected).fetch_optional(pool).await
}

/// Drop path and content, and keep the row: a note created again at the path continues its revisions.
pub(crate) async fn delete(pool: &DbPool, tenant: &str, store: &str, id: &str, expected: i64) -> DbResult<bool> {
    let result = sqlx::query("UPDATE items SET data = 'null', metadata = '{}', note_path = NULL, note_revision = note_revision + 1 WHERE id = $1 AND session_id = $2 AND tenant_id = $3 AND note_path IS NOT NULL AND note_revision = $4")
        .bind(id).bind(store).bind(tenant).bind(expected).execute(pool).await?;
    Ok(result.rows_affected() == 1)
}
