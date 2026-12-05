//! Database operations for durable cross-store blob-cleanup intents and item deletion.

use sqlx::Acquire;

use super::{batches, lifecycle};
use crate::utils::common::utcnow_str;

use crate::storage::{DatabaseBackend, DbPool, DbTransaction, file_search::Collection};
use crate::types::file_search::FileSearchError;

/// Runs `operation` on an acquired connection, temporarily raising SQLite
/// durability to `PRAGMA synchronous = FULL` when `require_full_sync` is set.
async fn with_sqlite_full_sync<T, F>(pool: &DbPool, require_full_sync: bool, operation: F) -> Result<T, FileSearchError>
where
    F: AsyncFnOnce(&mut sqlx::pool::PoolConnection<sqlx::Any>) -> Result<T, FileSearchError>,
{
    let mut connection = pool.acquire().await?;
    let sqlite = require_full_sync && DatabaseBackend::from_connection(&connection) == DatabaseBackend::Sqlite;
    if sqlite {
        sqlx::query("PRAGMA synchronous = FULL")
            .execute(&mut *connection)
            .await?;
    }
    let result = operation(&mut connection).await;
    if sqlite {
        // A failed reset leaves a more durable (but slower) connection.
        sqlx::query("PRAGMA synchronous = NORMAL")
            .execute(&mut *connection)
            .await?;
    }
    result
}

/// Record cleanup intent before publishing bytes. SQLite uses FULL sync so
/// a power loss cannot discard the intent while leaving a published blob.
pub(crate) async fn stage(
    pool: &DbPool,
    id: &str,
    owner_token: &str,
    lease_expires_at: i64,
) -> Result<(), FileSearchError> {
    with_sqlite_full_sync(pool, true, async |connection| {
        sqlx::query(
            "INSERT INTO file_search_blob_cleanup (file_id, owner_token, intent, lease_expires_at) \
             VALUES ($1, $2, 'upload', $3)",
        )
        .bind(id)
        .bind(owner_token)
        .bind(lease_expires_at)
        .execute(&mut **connection)
        .await?;
        Ok(())
    })
    .await
}

pub(crate) async fn refresh_upload_lease<'e, E>(
    executor: E,
    file_id: &str,
    owner_token: &str,
    lease_expires_at: i64,
) -> Result<u64, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Any>,
{
    Ok(sqlx::query(
        "UPDATE file_search_blob_cleanup SET lease_expires_at = $3 \
         WHERE file_id = $1 AND owner_token = $2 AND intent = 'upload'",
    )
    .bind(file_id)
    .bind(owner_token)
    .bind(lease_expires_at)
    .execute(executor)
    .await?
    .rows_affected())
}

pub(crate) async fn delete_upload_intent_in_tx(
    tx: &mut DbTransaction<'_>,
    file_id: &str,
    owner_token: &str,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "DELETE FROM file_search_blob_cleanup WHERE file_id = $1 AND owner_token = $2 AND intent = 'upload'",
    )
    .bind(file_id)
    .bind(owner_token)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}

pub(crate) async fn delete_item(
    pool: &DbPool,
    collection: Collection,
    id: &str,
    store_id: Option<&str>,
) -> Result<(), FileSearchError> {
    with_sqlite_full_sync(pool, matches!(collection, Collection::Files), async |connection| {
        let mut tx = connection.begin().await?;
        if !matches!(collection, Collection::Stores) {
            super::lock_source(&mut tx, id).await?;
        }
        if matches!(collection, Collection::Files) {
            batches::invalidate(&mut tx, None, Some(id)).await?;
            sqlx::query(
                "INSERT INTO file_search_blob_cleanup (file_id, owner_token, intent, lease_expires_at) \
                 SELECT id, 'delete', 'delete', 0 FROM file_search_files \
                 WHERE id = $1 AND content_base64 = '' \
                 ON CONFLICT (file_id) DO UPDATE SET owner_token = 'delete', intent = 'delete', lease_expires_at = 0",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        if let Some(store_id) = store_id {
            if !lifecycle::lock_store(&mut tx, store_id).await? {
                return Err(lifecycle::expired_store());
            }
            lifecycle::require_live_store(&mut tx, store_id, utcnow_str()).await?;
            batches::invalidate(&mut tx, Some(store_id), Some(id)).await?;
        } else if matches!(collection, Collection::Stores) {
            if !lifecycle::lock_store(&mut tx, id).await? {
                return Err(lifecycle::expired_store());
            }
            batches::invalidate(&mut tx, Some(id), None).await?;
        }
        let filter = if store_id.is_some() {
            " AND store_id = $2 AND file_id IN \
             (SELECT id FROM file_search_files WHERE expires_at IS NULL OR expires_at > $3)"
        } else {
            ""
        };
        let sql = format!(
            "DELETE FROM {} WHERE {} = $1{filter}",
            collection.table(),
            collection.id()
        );
        let mut query = sqlx::query(&sql).bind(id);
        if let Some(store_id) = store_id {
            query = query.bind(store_id).bind(utcnow_str());
        }
        if query.execute(&mut *tx).await?.rows_affected() == 0 {
            return Err(FileSearchError::NotFound("File or vector store not found".into()));
        }
        tx.commit().await?;
        Ok(())
    })
    .await
}

pub(crate) async fn pending(pool: &DbPool, id: &str) -> Result<Option<String>, FileSearchError> {
    sqlx::query_scalar(
        "SELECT owner_token FROM file_search_blob_cleanup \
         WHERE file_id = $1 AND intent IN ('delete', 'recovery')",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(Into::into)
}

pub(crate) async fn complete(pool: &DbPool, id: &str, owner_token: &str) -> Result<(), FileSearchError> {
    // A claimed upload can still finish a write after recovery removes its
    // currently visible bytes. Keep that tombstone for later sweeps until
    // the original publisher can be proved quiescent.
    sqlx::query(
        "DELETE FROM file_search_blob_cleanup WHERE file_id = $1 AND owner_token = $2 AND intent != 'abandoned'",
    )
    .bind(id)
    .bind(owner_token)
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) async fn batch(pool: &DbPool, limit: i64, now: i64) -> Result<Vec<String>, FileSearchError> {
    sqlx::query_scalar(
        "SELECT file_id FROM file_search_blob_cleanup WHERE lease_expires_at <= $1 \
         ORDER BY lease_expires_at, file_id LIMIT $2",
    )
    .bind(now)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(Into::into)
}

/// Atomically fence a stale publisher before removing any of its bytes.
pub(crate) async fn claim(
    pool: &DbPool,
    id: &str,
    owner_token: &str,
    now: i64,
    lease_expires_at: i64,
) -> Result<bool, FileSearchError> {
    with_sqlite_full_sync(pool, true, async |connection| {
        let updated = sqlx::query(
            "UPDATE file_search_blob_cleanup SET owner_token = $2, \
             intent = CASE WHEN intent IN ('upload', 'abandoned') THEN 'abandoned' ELSE 'recovery' END, \
             lease_expires_at = $4 WHERE file_id = $1 AND lease_expires_at <= $3",
        )
        .bind(id)
        .bind(owner_token)
        .bind(now)
        .bind(lease_expires_at)
        .execute(&mut **connection)
        .await?
        .rows_affected();
        Ok(updated != 0)
    })
    .await
}
