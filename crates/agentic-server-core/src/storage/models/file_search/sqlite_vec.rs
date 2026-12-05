//! Transactional sqlite-vec index queries, publication, and orphan recovery.

use std::collections::HashMap;

use sqlx::{SqliteConnection, SqlitePool};

use super::{in_placeholders, lifecycle};
use crate::storage::file_search::{ChunkOrigin, Collection, PreparedAttachment};
use crate::types::file_search::FileSearchError;
use crate::utils::common::utcnow_str;

/// Extension-backed index persistence; metadata and vec0 rows share SQLite transactions.
pub(crate) struct SqliteVecIndex {
    pool: SqlitePool,
}

#[derive(sqlx::FromRow)]
pub(crate) struct NearestRow {
    #[sqlx(flatten)]
    pub origin: ChunkOrigin,
    pub data: Option<String>,
    pub distance: Option<f64>,
}

impl SqliteVecIndex {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub(crate) fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Confirms the `sqlite-vec` extension loaded and metadata tables exist.
    pub(crate) async fn verify_extension(&self) -> Result<(), FileSearchError> {
        let _: String = sqlx::query_scalar("SELECT vec_version()").fetch_one(&self.pool).await?;
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM file_search_chunks")
            .fetch_one(&self.pool)
            .await?;
        Ok(())
    }

    pub(crate) async fn corpus_stats(&self, store_ids: &[String]) -> Result<(i64, i64), FileSearchError> {
        let placeholders = in_placeholders(store_ids.len());
        let sql = format!(
            "SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(data AS BLOB))), 0) \
             FROM file_search_chunks WHERE store_id IN ({placeholders}) \
             AND file_id IN (SELECT id FROM file_search_files WHERE expires_at IS NULL OR expires_at > ${deadline})",
            deadline = store_ids.len() + 1,
        );
        let mut query = sqlx::query_as::<_, (i64, i64)>(&sql);
        for store_id in store_ids {
            query = query.bind(store_id);
        }
        Ok(query.bind(utcnow_str()).fetch_one(&self.pool).await?)
    }

    pub(crate) async fn nearest_rows(
        connection: &mut SqliteConnection,
        table: &str,
        store_id: &str,
        encoded: &str,
        k: i64,
    ) -> Result<Vec<NearestRow>, FileSearchError> {
        let sql = format!(
            "SELECT chunks.store_id, chunks.file_id, chunks.chunk_index, a.generation, \
             CASE WHEN files.expires_at IS NULL OR files.expires_at > $4 THEN chunks.data END AS data, nearest.distance FROM \
             (SELECT rowid, distance FROM {table} WHERE embedding MATCH $1 AND k = $2) AS nearest \
             JOIN file_search_vec_map AS indexed ON indexed.id = nearest.rowid \
             JOIN file_search_chunks AS chunks ON chunks.store_id = indexed.store_id \
               AND chunks.file_id = indexed.file_id AND chunks.chunk_index = indexed.chunk_index \
             JOIN file_search_files AS files ON files.id = chunks.file_id \
             JOIN file_search_attachments a ON a.store_id = chunks.store_id AND a.file_id = chunks.file_id \
             WHERE indexed.store_id = $3 ORDER BY nearest.distance"
        );
        Ok(sqlx::query_as(&sql)
            .bind(encoded)
            .bind(k)
            .bind(store_id)
            .bind(utcnow_str())
            .fetch_all(connection)
            .await?)
    }

    pub(crate) async fn validate_index_rows(
        connection: &mut SqliteConnection,
        store_id: &str,
        table: &str,
    ) -> Result<(i64, i64), FileSearchError> {
        let published_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_search_chunks WHERE store_id = $1")
            .bind(store_id)
            .fetch_one(&mut *connection)
            .await?;
        let indexed_published_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM file_search_vec_map AS indexed \
             JOIN file_search_chunks AS chunks ON chunks.store_id = indexed.store_id \
               AND chunks.file_id = indexed.file_id AND chunks.chunk_index = indexed.chunk_index \
             WHERE indexed.store_id = $1",
        )
        .bind(store_id)
        .fetch_one(&mut *connection)
        .await?;
        let index_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_search_vec_map WHERE store_id = $1")
            .bind(store_id)
            .fetch_one(&mut *connection)
            .await?;
        if published_rows == 0 && index_rows == 0 {
            return Ok((0, 0));
        }
        let vector_rows: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(&mut *connection)
            .await?;
        if indexed_published_rows != published_rows || vector_rows != index_rows {
            return Err(FileSearchError::Unavailable(
                "SQLite vector index is incomplete; recreate this vector store".into(),
            ));
        }
        Ok((published_rows, index_rows))
    }

    pub(crate) async fn stage(
        &self,
        connection: &mut SqliteConnection,
        store_id: &str,
        attachments: &[PreparedAttachment],
    ) -> Result<(), FileSearchError> {
        let Some(dimensions) = attachments
            .iter()
            .find_map(|attachment| (attachment.dimensions > 0).then_some(attachment.dimensions))
        else {
            return Ok(());
        };
        if attachments.iter().any(|attachment| attachment.dimensions != dimensions) {
            return Err(FileSearchError::Conflict(
                "Vector store attachments have incompatible embedding dimensions".into(),
            ));
        }
        let dimensions = usize::try_from(dimensions).map_err(|_| FileSearchError::ProviderProtocol)?;
        if !(1..=4096).contains(&dimensions) {
            return Err(FileSearchError::InvalidRequest(
                "sqlite-vec supports embedding dimensions from 1 to 4096".into(),
            ));
        }
        let table = table_name(store_id)?;
        sqlx::query(&format!(
            "CREATE VIRTUAL TABLE IF NOT EXISTS {table} USING vec0(embedding float[{dimensions}] distance_metric=cosine)"
        ))
        .execute(&mut *connection)
        .await?;
        for attachment in attachments {
            for chunk in &attachment.chunks {
                let vector = chunk.embedding.as_ref().ok_or_else(|| {
                    FileSearchError::InvalidRequest("A semantic chunk is missing its embedding".into())
                })?;
                if vector.len() != dimensions {
                    return Err(FileSearchError::Conflict(
                        "Vector store attachments have incompatible embedding dimensions".into(),
                    ));
                }
                let encoded = normalized_vector(vector)?;
                let chunk_index = i64::try_from(chunk.chunk_index)
                    .map_err(|_| FileSearchError::InvalidRequest("Too many chunks".into()))?;
                // Reuse a staged row left by an interrupted publication, but never
                // replace an index entry whose metadata has already been published.
                let row_id: i64 = sqlx::query_scalar(
                    "INSERT INTO file_search_vec_map (store_id, file_id, chunk_index, created_at) \
                     VALUES ($1, $2, $3, $4) \
                     ON CONFLICT(store_id, file_id, chunk_index) DO UPDATE SET created_at = excluded.created_at \
                     WHERE NOT EXISTS (SELECT 1 FROM file_search_chunks AS published \
                       WHERE published.store_id = file_search_vec_map.store_id \
                         AND published.file_id = file_search_vec_map.file_id \
                         AND published.chunk_index = file_search_vec_map.chunk_index) \
                     RETURNING id",
                )
                .bind(store_id)
                .bind(&attachment.object.id)
                .bind(chunk_index)
                .bind(utcnow_str())
                .fetch_optional(&mut *connection)
                .await?
                .ok_or_else(|| FileSearchError::Conflict("File is already indexed in this vector store".into()))?;
                sqlx::query(&format!("DELETE FROM {table} WHERE rowid = $1"))
                    .bind(row_id)
                    .execute(&mut *connection)
                    .await?;
                sqlx::query(&format!("INSERT INTO {table} (rowid, embedding) VALUES ($1, $2)"))
                    .bind(row_id)
                    .bind(encoded)
                    .execute(&mut *connection)
                    .await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn remove_index_rows(
        &self,
        collection: Collection,
        id: &str,
        store_id: Option<&str>,
    ) -> Result<(), FileSearchError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let filter = match collection {
            Collection::Files => "indexed.file_id = $1",
            Collection::Stores => "indexed.store_id = $1",
            Collection::Attachments => "indexed.file_id = $1 AND indexed.store_id = $2",
        };
        let sql = format!(
            "SELECT indexed.id, indexed.store_id FROM file_search_vec_map AS indexed \
             WHERE {filter} AND NOT EXISTS \
             (SELECT 1 FROM file_search_chunks AS chunks WHERE chunks.store_id = indexed.store_id \
               AND chunks.file_id = indexed.file_id AND chunks.chunk_index = indexed.chunk_index)"
        );
        let mut query = sqlx::query_as::<_, (i64, String)>(&sql).bind(id);
        if matches!(collection, Collection::Attachments) {
            let store_id = store_id.ok_or_else(|| FileSearchError::InvalidRequest("Missing vector store ID".into()))?;
            query = query.bind(store_id);
        }
        let rows = query.fetch_all(&mut *tx).await?;
        delete_orphan_rows(&mut tx, rows).await?;
        if matches!(collection, Collection::Stores) {
            drop_table_if_store_inactive(&mut tx, id, &table_name(id)?).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn expire_store(&self, id: &str) -> Result<bool, FileSearchError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let expired = sqlx::query(lifecycle::EXPIRE_STORE)
            .bind(id)
            .bind(utcnow_str())
            .execute(&mut *tx)
            .await?
            .rows_affected()
            == 1;
        if expired {
            sqlx::query(lifecycle::DELETE_STORE_ATTACHMENTS)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM file_search_vec_map WHERE store_id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            let table = table_name(id)?;
            sqlx::query(&format!("DROP TABLE IF EXISTS {table}"))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(expired)
    }

    pub(crate) async fn recover_orphans(&self) -> Result<(), FileSearchError> {
        // Publication and index staging share a transaction. BEGIN IMMEDIATE
        // excludes concurrent writers while orphan candidates are selected.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT indexed.id, indexed.store_id FROM file_search_vec_map AS indexed \
             LEFT JOIN file_search_chunks AS chunks ON chunks.store_id = indexed.store_id \
               AND chunks.file_id = indexed.file_id AND chunks.chunk_index = indexed.chunk_index \
             WHERE chunks.store_id IS NULL",
        )
        .fetch_all(&mut *tx)
        .await?;
        delete_orphan_rows(&mut tx, rows).await?;
        // A failed store deletion can leave an empty vec0 table after all map
        // rows have been removed. Reclaim only names generated from store UUIDs.
        let tables: Vec<String> =
            sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'file_search_vec_%'")
                .fetch_all(&mut *tx)
                .await?;
        for table in tables {
            let Some(suffix) = table.strip_prefix("file_search_vec_") else {
                continue;
            };
            let Ok(uuid) = uuid::Uuid::parse_str(suffix) else {
                continue;
            };
            let store_id = format!("vs_{uuid}");
            if table_name(&store_id)? != table {
                continue;
            }
            drop_table_if_store_inactive(&mut tx, &store_id, &table).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

async fn delete_orphan_rows(
    connection: &mut SqliteConnection,
    rows: Vec<(i64, String)>,
) -> Result<(), FileSearchError> {
    let mut tables = HashMap::new();
    for (row_id, row_store_id) in rows {
        let table = table_name(&row_store_id)?;
        let exists = if let Some(exists) = tables.get(&table) {
            *exists
        } else {
            let exists: Option<String> =
                sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' AND name = $1")
                    .bind(&table)
                    .fetch_optional(&mut *connection)
                    .await?;
            tables.insert(table.clone(), exists.is_some());
            exists.is_some()
        };
        if exists {
            sqlx::query(&format!("DELETE FROM {table} WHERE rowid = $1"))
                .bind(row_id)
                .execute(&mut *connection)
                .await?;
        }
        sqlx::query("DELETE FROM file_search_vec_map WHERE id = $1")
            .bind(row_id)
            .execute(&mut *connection)
            .await?;
    }
    Ok(())
}

async fn drop_table_if_store_inactive(
    connection: &mut SqliteConnection,
    store_id: &str,
    table: &str,
) -> Result<(), FileSearchError> {
    let live: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM file_search_stores WHERE id = $1 AND lifecycle_status != 'expired'")
            .bind(store_id)
            .fetch_optional(&mut *connection)
            .await?;
    if live.is_none() {
        sqlx::query(&format!("DROP TABLE IF EXISTS {table}"))
            .execute(&mut *connection)
            .await?;
    }
    Ok(())
}

pub(crate) fn table_name(store_id: &str) -> Result<String, FileSearchError> {
    let id = store_id
        .strip_prefix("vs_")
        .ok_or_else(|| FileSearchError::InvalidRequest("Invalid vector store ID".into()))?;
    let id =
        uuid::Uuid::parse_str(id).map_err(|_| FileSearchError::InvalidRequest("Invalid vector store ID".into()))?;
    Ok(format!("file_search_vec_{}", id.simple()))
}

pub(crate) fn normalized_vector(vector: &[f64]) -> Result<String, FileSearchError> {
    if vector.is_empty() || vector.iter().any(|value| !value.is_finite()) {
        return Err(FileSearchError::ProviderProtocol);
    }
    let scale = vector.iter().map(|value| value.abs()).fold(0.0_f64, f64::max);
    let normalized = if scale == 0.0 {
        vec![0.0_f64; vector.len()]
    } else {
        let norm = vector.iter().map(|value| (value / scale).powi(2)).sum::<f64>().sqrt();
        // sqlite-vec converts the JSON numbers to its f32 storage format.
        // Keep the normalized values as f64 here to avoid an unchecked cast.
        vector.iter().map(|value| value / scale / norm).collect()
    };
    Ok(serde_json::to_string(&normalized)?)
}
