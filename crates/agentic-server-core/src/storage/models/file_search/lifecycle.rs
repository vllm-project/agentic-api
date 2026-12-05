//! Vector-store lifecycle queries and atomic metadata updates.

use std::collections::HashMap;

use sqlx::FromRow;

use super::in_placeholders;
use crate::storage::{
    DbPool, DbTransaction,
    file_search::{StoredChunk, validate_capacity_with_limit},
};
use crate::types::file_search::{
    AttachmentStatus, FileAttributes, FileCounts, FileSearchError, UpdateVectorStoreRequest,
    VectorStoreExpirationAnchor, VectorStoreExpiresAfter, VectorStoreFileObject, VectorStoreObject, VectorStoreStatus,
};
use crate::utils::common::utcnow_str;

const SECONDS_PER_DAY: i64 = 86_400;
pub(super) const EXPIRE_STORE: &str = "UPDATE file_search_stores SET lifecycle_status = 'expired' \
    WHERE id = $1 AND lifecycle_status != 'expired' AND expires_at <= $2";
pub(super) const DELETE_STORE_ATTACHMENTS: &str = "DELETE FROM file_search_attachments WHERE store_id = $1";

#[derive(FromRow)]
struct StoreLifecycle {
    data: String,
    last_active_at: Option<i64>,
    expires_after_days: Option<i64>,
    expires_at: Option<i64>,
    lifecycle_status: String,
}

impl StoreLifecycle {
    fn object(&self, now: i64) -> Result<VectorStoreObject, FileSearchError> {
        let mut object: VectorStoreObject = serde_json::from_str(&self.data)?;
        object.last_active_at = self.last_active_at;
        object.expires_at = self.expires_at;
        object.expires_after = self
            .expires_after_days
            .map(|days| {
                u16::try_from(days)
                    .map(|days| VectorStoreExpiresAfter {
                        anchor: VectorStoreExpirationAnchor::LastActiveAt,
                        days,
                    })
                    .map_err(|_| FileSearchError::Unavailable("Stored expiration policy is invalid".into()))
            })
            .transpose()?;
        object.status = if self.lifecycle_status == "expired" || self.expires_at.is_some_and(|deadline| deadline <= now)
        {
            VectorStoreStatus::Expired
        } else {
            VectorStoreStatus::Completed
        };
        object.file_counts = FileCounts::default();
        object.usage_bytes = 0;
        Ok(object)
    }
}

pub(crate) async fn lock_store(tx: &mut DbTransaction<'_>, id: &str) -> Result<bool, FileSearchError> {
    Ok(sqlx::query("UPDATE file_search_stores SET id = id WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?
        .rows_affected()
        == 1)
}

pub(crate) fn expired_store() -> FileSearchError {
    FileSearchError::NotFound("Vector store not found or expired".into())
}

pub(crate) async fn require_live_store(tx: &mut DbTransaction<'_>, id: &str, now: i64) -> Result<(), FileSearchError> {
    let row: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(1 AS BIGINT) FROM file_search_stores WHERE id = $1 AND lifecycle_status != 'expired' \
         AND (expires_at IS NULL OR expires_at > $2)",
    )
    .bind(id)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    row.ok_or_else(expired_store).map(|_| ())
}

#[derive(FromRow)]
struct StoreSummary {
    #[sqlx(flatten)]
    lifecycle: StoreLifecycle,
    status: Option<String>,
    attachment_count: Option<i64>,
    attachment_bytes: Option<i64>,
}

pub(crate) async fn store_objects(
    pool: &DbPool,
    ids: &[&str],
) -> Result<HashMap<String, VectorStoreObject>, FileSearchError> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = in_placeholders(ids.len());
    let timestamp = ids.len() + 1;
    let query = format!(
        "WITH counts AS (SELECT store_id, status, COUNT(*) AS attachment_count, \
         CAST(COALESCE(SUM(usage_bytes), 0) AS BIGINT) AS attachment_bytes \
         FROM file_search_attachments WHERE store_id IN ({placeholders}) \
         AND file_id IN (SELECT id FROM file_search_files WHERE expires_at IS NULL OR expires_at > ${timestamp}) \
         GROUP BY store_id, status) \
         SELECT stores.data, stores.last_active_at, stores.expires_after_days, stores.expires_at, \
         stores.lifecycle_status, counts.status, counts.attachment_count, counts.attachment_bytes \
         FROM file_search_stores AS stores LEFT JOIN counts ON counts.store_id = stores.id \
         AND stores.lifecycle_status != 'expired' AND (stores.expires_at IS NULL OR stores.expires_at > ${timestamp}) \
         WHERE stores.id IN ({placeholders})"
    );
    let mut rows = sqlx::query_as::<_, StoreSummary>(&query);
    for id in ids {
        rows = rows.bind(id);
    }
    let mut connection = pool.acquire().await?;
    let now = utcnow_str();
    let mut stores = HashMap::with_capacity(ids.len());
    for row in rows.bind(now).fetch_all(&mut *connection).await? {
        let object = row.lifecycle.object(now)?;
        let store = stores.entry(object.id.clone()).or_insert(object);
        let Some(status) = row.status.as_deref() else {
            continue;
        };
        let count = row.attachment_count.unwrap_or_default();
        match status {
            "in_progress" => {
                store.file_counts.in_progress = count;
                store.status = VectorStoreStatus::InProgress;
            }
            "completed" => store.file_counts.completed = count,
            "cancelled" => store.file_counts.cancelled = count,
            "failed" => store.file_counts.failed = count,
            _ => {
                return Err(FileSearchError::Unavailable(
                    "Stored attachment status is invalid".into(),
                ));
            }
        }
        store.file_counts.total += count;
        store.usage_bytes += row.attachment_bytes.unwrap_or_default();
    }
    Ok(stores)
}

pub(crate) async fn update_store(
    pool: &DbPool,
    id: &str,
    request: UpdateVectorStoreRequest,
) -> Result<(), FileSearchError> {
    let mut tx = pool.begin().await?;
    if !lock_store(&mut tx, id).await? {
        return Err(expired_store());
    }
    let now = utcnow_str();
    require_live_store(&mut tx, id, now).await?;
    let row: StoreLifecycle = sqlx::query_as(
        "SELECT data, last_active_at, expires_after_days, expires_at, lifecycle_status \
         FROM file_search_stores WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let mut object = row.object(now)?;
    if let Some(name) = request.name.0 {
        object.name = name.unwrap_or_default();
    }
    if let Some(metadata) = request.metadata.0 {
        object.metadata = metadata;
    }
    if let Some(policy) = request.expires_after.0 {
        object.expires_after = policy;
        object.expires_at = object.expires_after.as_ref().map(|policy| {
            object
                .last_active_at
                .unwrap_or(object.created_at)
                .saturating_add(i64::from(policy.days) * SECONDS_PER_DAY)
        });
    }
    sqlx::query("UPDATE file_search_stores SET data = $2, expires_after_days = $3, expires_at = $4 WHERE id = $1")
        .bind(id)
        .bind(serde_json::to_string(&object)?)
        .bind(object.expires_after.as_ref().map(|policy| i64::from(policy.days)))
        .bind(object.expires_at)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

pub(super) const TOUCH_LIVE_STORE: &str = "UPDATE file_search_stores \
    SET last_active_at = $2, expires_at = $2 + expires_after_days * 86400 WHERE id = $1 \
    AND lifecycle_status != 'expired' AND (expires_at IS NULL OR expires_at > $2)";

pub(crate) async fn refresh_activity(pool: &DbPool, ids: &[String]) -> Result<(), FileSearchError> {
    let mut ids: Vec<_> = ids.iter().collect();
    ids.sort_unstable();
    ids.dedup();
    let mut tx = pool.begin().await?;
    for id in &ids {
        if !lock_store(&mut tx, id).await? {
            return Err(expired_store());
        }
    }
    let now = utcnow_str();
    for id in ids {
        let changed = sqlx::query(TOUCH_LIVE_STORE)
            .bind(id)
            .bind(now)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if changed != 1 {
            return Err(expired_store());
        }
    }
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn due_store_ids(pool: &DbPool, limit: i64) -> Result<Vec<String>, FileSearchError> {
    let mut connection = pool.acquire().await?;
    Ok(sqlx::query_scalar(
        "SELECT id FROM file_search_stores WHERE lifecycle_status != 'expired' AND expires_at <= $1 \
         ORDER BY expires_at, id LIMIT $2",
    )
    .bind(utcnow_str())
    .bind(limit)
    .fetch_all(&mut *connection)
    .await?)
}

pub(crate) async fn expire_store(pool: &DbPool, id: &str) -> Result<bool, FileSearchError> {
    let mut tx = pool.begin().await?;
    // Take the write guard first: the policy may change while cleanup is waiting.
    if !lock_store(&mut tx, id).await? {
        return Ok(false);
    }
    let expired = sqlx::query(EXPIRE_STORE)
        .bind(id)
        .bind(utcnow_str())
        .execute(&mut *tx)
        .await?
        .rows_affected()
        == 1;
    if expired {
        super::batches::invalidate(&mut tx, Some(id), None).await?;
        sqlx::query(DELETE_STORE_ATTACHMENTS).bind(id).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(expired)
}

pub(crate) async fn update_attachment(
    pool: &DbPool,
    store_id: &str,
    file_id: &str,
    attributes: FileAttributes,
    max_bytes: i64,
) -> Result<VectorStoreFileObject, FileSearchError> {
    let mut tx = pool.begin().await?;
    super::lock_source(&mut tx, file_id).await?;
    if !lock_store(&mut tx, store_id).await? {
        return Err(expired_store());
    }
    let now = utcnow_str();
    require_live_store(&mut tx, store_id, now).await?;
    let data: String =
        sqlx::query_scalar("SELECT data FROM file_search_attachments WHERE store_id = $1 AND file_id = $2")
            .bind(store_id)
            .bind(file_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| FileSearchError::NotFound("Vector store file not found".into()))?;
    let mut object: VectorStoreFileObject = serde_json::from_str(&data)?;
    object.attributes = attributes;
    let serialized = serde_json::to_string(&object)?;
    let changed = sqlx::query(
        "UPDATE file_search_attachments SET data = $3 WHERE store_id = $1 AND file_id = $2 \
         AND file_id IN (SELECT id FROM file_search_files WHERE expires_at IS NULL OR expires_at > $4)",
    )
    .bind(store_id)
    .bind(file_id)
    .bind(&serialized)
    .bind(utcnow_str())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if changed != 1 {
        return Err(FileSearchError::NotFound("Vector store file not found".into()));
    }
    if object.status == AttachmentStatus::InProgress {
        super::batches::update_pending_snapshot(&mut tx, store_id, file_id, &serialized).await?;
    }
    let other_bytes: i64 = sqlx::query_scalar(
        "SELECT CAST(COALESCE(SUM(storage_bytes), 0) AS BIGINT) \
         FROM file_search_attachments WHERE store_id = $1 AND file_id != $2",
    )
    .bind(store_id)
    .bind(file_id)
    .fetch_one(&mut *tx)
    .await?;
    let rows: Vec<(i64, String)> =
        sqlx::query_as("SELECT chunk_index, data FROM file_search_chunks WHERE store_id = $1 AND file_id = $2")
            .bind(store_id)
            .bind(file_id)
            .fetch_all(&mut *tx)
            .await?;
    let mut bytes = 0i64;
    for (index, data) in rows {
        let mut chunk: StoredChunk = serde_json::from_str(&data)?;
        chunk.attributes.clone_from(&object.attributes);
        let data = serde_json::to_string(&chunk)?;
        bytes = bytes.saturating_add(i64::try_from(data.len()).unwrap_or(i64::MAX));
        validate_capacity_with_limit(other_bytes.saturating_add(bytes), 0, max_bytes)?;
        sqlx::query(
            "UPDATE file_search_chunks SET data = $4 WHERE store_id = $1 AND file_id = $2 AND chunk_index = $3",
        )
        .bind(store_id)
        .bind(file_id)
        .bind(index)
        .bind(data)
        .execute(&mut *tx)
        .await?;
    }
    let now = utcnow_str();
    require_live_store(&mut tx, store_id, now).await?;
    let changed = sqlx::query(
        "UPDATE file_search_attachments SET storage_bytes = $3 WHERE store_id = $1 AND file_id = $2 \
         AND file_id IN (SELECT id FROM file_search_files WHERE expires_at IS NULL OR expires_at > $4)",
    )
    .bind(store_id)
    .bind(file_id)
    .bind(bytes)
    .bind(now)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if changed != 1 {
        return Err(FileSearchError::NotFound("Vector store file not found".into()));
    }
    tx.commit().await?;
    Ok(object)
}

pub(crate) async fn parsed_content(
    pool: &DbPool,
    store_id: &str,
    file_id: &str,
) -> Result<Option<String>, FileSearchError> {
    let mut connection = pool.acquire().await?;
    let row: Option<Option<String>> = sqlx::query_scalar(
        "SELECT parsed_content FROM file_search_attachments WHERE store_id = $1 AND file_id = $2 AND status = 'completed' \
         AND store_id IN (SELECT id FROM file_search_stores WHERE lifecycle_status != 'expired' \
             AND (expires_at IS NULL OR expires_at > $3)) \
         AND file_id IN (SELECT id FROM file_search_files WHERE expires_at IS NULL OR expires_at > $3)",
    )
    .bind(store_id)
    .bind(file_id)
    .bind(utcnow_str())
    .fetch_optional(&mut *connection)
    .await?;
    row.ok_or_else(|| FileSearchError::NotFound("Completed vector store file not found".into()))
}
