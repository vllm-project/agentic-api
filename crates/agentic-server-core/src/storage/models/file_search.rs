//! Database operations for file-search metadata, attachments, and chunks.

use std::collections::HashMap;

use futures::TryStreamExt;
use sqlx::FromRow;

use crate::storage::{
    DbPool, DbTransaction,
    file_search::{
        Collection, MAX_CORPUS_BYTES, MAX_CORPUS_CHUNKS, PreparedAttachment, SQLITE_VEC_MAX_CORPUS_BYTES, StoredChunk,
        validate_capacity_with_limit,
    },
};
use crate::types::file_search::{FileObject, FileSearchError, ListOrder, ListParams};

pub(crate) mod blob_cleanup;
pub(crate) mod pgvector;
pub(crate) mod sqlite_vec;

/// Stored vector-store embedding metadata.
#[derive(FromRow)]
pub struct StoredVectorStore {
    pub embedding_identity: String,
    pub embedding_dimensions: i64,
}

/// Builds `$1, $2, ..., $n` placeholders for `IN (...)` clauses.
pub(crate) fn in_placeholders(len: usize) -> String {
    (1..=len)
        .map(|index| format!("${index}"))
        .collect::<Vec<_>>()
        .join(", ")
}

macro_rules! define_store_publication {
    ($insert_store:ident, $publish_attachment:ident, $connection:ty, $max_bytes:expr, [$($deref:tt)*]) => {
        pub(crate) async fn $insert_store(
            connection: &mut $connection,
            id: &str,
            created_at: i64,
            data: &str,
            embedding_identity: &str,
        ) -> Result<(), FileSearchError> {
            sqlx::query(
                "INSERT INTO file_search_stores (id, created_at, data, embedding_identity, embedding_dimensions) \
                 VALUES ($1, $2, $3, $4, 0)",
            )
            .bind(id)
            .bind(created_at)
            .bind(data)
            .bind(embedding_identity)
            .execute(&mut $($deref)* connection)
            .await?;
            Ok(())
        }

        pub(crate) async fn $publish_attachment(
            connection: &mut $connection,
            store_id: &str,
            identity: &str,
            attachment: &PreparedAttachment,
            chunks: &[String],
            storage_bytes: i64,
        ) -> Result<(), FileSearchError> {
            // The conditional write serializes concurrent ingestions and establishes the
            // model dimension exactly once; no network work takes place in this transaction.
            let changed = sqlx::query(
                "UPDATE file_search_stores SET embedding_dimensions = $1 \
                 WHERE id = $2 AND embedding_identity = $3 \
                 AND (embedding_dimensions = 0 OR embedding_dimensions = $1)",
            )
            .bind(attachment.dimensions)
            .bind(store_id)
            .bind(identity)
            .execute(&mut $($deref)* connection)
            .await?
            .rows_affected();
            if changed != 1 {
                return Err(FileSearchError::Conflict(
                    "Vector store embedding configuration changed or the vector store was deleted".into(),
                ));
            }
            let bytes: i64 = sqlx::query_scalar(
                "SELECT CAST(COALESCE(SUM(storage_bytes), 0) AS BIGINT) \
                 FROM file_search_attachments WHERE store_id = $1",
            )
            .bind(store_id)
            .fetch_one(&mut $($deref)* connection)
            .await?;
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_search_chunks WHERE store_id = $1")
                .bind(store_id)
                .fetch_one(&mut $($deref)* connection)
                .await?;
            validate_capacity_with_limit(
                bytes.saturating_add(storage_bytes),
                count.saturating_add(i64::try_from(chunks.len()).unwrap_or(i64::MAX)),
                $max_bytes,
            )?;
            let object = &attachment.object;
            let inserted = sqlx::query(
                "INSERT INTO file_search_attachments (store_id, file_id, created_at, usage_bytes, data, storage_bytes) \
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(store_id)
            .bind(&object.id)
            .bind(object.created_at)
            .bind(object.usage_bytes)
            .bind(serde_json::to_string(object)?)
            .bind(storage_bytes)
            .execute(&mut $($deref)* connection)
            .await;
            if let Err(sqlx::Error::Database(error)) = &inserted {
                if error.is_unique_violation() {
                    return Err(FileSearchError::Conflict(
                        "File is already attached to this vector store".into(),
                    ));
                }
                if error.is_foreign_key_violation() {
                    return Err(FileSearchError::NotFound("File was deleted during ingestion".into()));
                }
            }
            inserted?;
            for (chunk, data) in attachment.chunks.iter().zip(chunks) {
                let index = i64::try_from(chunk.chunk_index)
                    .map_err(|_| FileSearchError::InvalidRequest("Too many chunks".into()))?;
                sqlx::query(
                    "INSERT INTO file_search_chunks (store_id, file_id, chunk_index, data) VALUES ($1, $2, $3, $4)",
                )
                .bind(store_id)
                .bind(&object.id)
                .bind(index)
                .bind(data)
                .execute(&mut $($deref)* connection)
                .await?;
            }
            Ok(())
        }
    };
}

define_store_publication!(insert_store, publish_attachment, DbTransaction<'_>, MAX_CORPUS_BYTES, [* *]);
define_store_publication!(
    insert_store_sqlite,
    publish_attachment_sqlite,
    sqlx::SqliteConnection,
    SQLITE_VEC_MAX_CORPUS_BYTES,
    [*]
);

pub(crate) async fn insert_file_if_owned_in_tx(
    tx: &mut DbTransaction<'_>,
    file: &FileObject,
    data: &str,
    content_type: &str,
    owner_token: &str,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "INSERT INTO file_search_files (id, created_at, data, content_type, content_base64, purpose) \
         SELECT $1, $2, $3, $4, '', $6 WHERE EXISTS (SELECT 1 FROM file_search_blob_cleanup \
         WHERE file_id = $1 AND owner_token = $5 AND intent = 'upload')",
    )
    .bind(&file.id)
    .bind(file.created_at)
    .bind(data)
    .bind(content_type)
    .bind(owner_token)
    .bind(&file.purpose)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}

pub(crate) async fn get_file_row(pool: &DbPool, id: &str) -> Result<Option<(String, String, String)>, sqlx::Error> {
    sqlx::query_as("SELECT data, content_type, content_base64 FROM file_search_files WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
}

pub(crate) async fn get_data(pool: &DbPool, collection: Collection, id: &str) -> Result<Option<String>, sqlx::Error> {
    let sql = format!("SELECT data FROM {} WHERE {} = $1", collection.table(), collection.id());
    sqlx::query_scalar(&sql).bind(id).fetch_optional(pool).await
}

pub(crate) async fn get_store(pool: &DbPool, id: &str) -> Result<Option<StoredVectorStore>, sqlx::Error> {
    sqlx::query_as("SELECT embedding_identity, embedding_dimensions FROM file_search_stores WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
}

pub(crate) async fn stores_attachment_stats(
    pool: &DbPool,
    store_ids: &[&str],
) -> Result<HashMap<String, (i64, i64)>, sqlx::Error> {
    let placeholders = in_placeholders(store_ids.len());
    let sql = format!(
        "SELECT store_id, COUNT(*), CAST(COALESCE(SUM(usage_bytes), 0) AS BIGINT) \
         FROM file_search_attachments WHERE store_id IN ({placeholders}) GROUP BY store_id"
    );
    let mut query = sqlx::query_as::<_, (String, i64, i64)>(&sql);
    for id in store_ids {
        query = query.bind(id);
    }
    Ok(query
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|(id, count, bytes)| (id, (count, bytes)))
        .collect())
}

pub(crate) async fn get_attachment_data(
    pool: &DbPool,
    store_id: &str,
    file_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT data FROM file_search_attachments WHERE store_id = $1 AND file_id = $2")
        .bind(store_id)
        .bind(file_id)
        .fetch_optional(pool)
        .await
}

pub(crate) async fn list_collection_data(
    pool: &DbPool,
    collection: Collection,
    scope: Option<(&'static str, &str)>,
    params: &ListParams,
) -> Result<Vec<String>, FileSearchError> {
    let ascending = matches!(params.order.unwrap_or_default(), ListOrder::Asc);
    let cursor = params.after.as_deref().or(params.before.as_deref()).unwrap_or("");
    let mut created = 0i64;
    if !cursor.is_empty() {
        let filter = scope.map_or_else(String::new, |(column, _)| format!(" AND {column} = $2"));
        let sql = format!(
            "SELECT created_at FROM {} WHERE {} = $1{filter}",
            collection.table(),
            collection.id()
        );
        let mut query = sqlx::query_scalar(&sql).bind(cursor);
        if let Some((_, value)) = scope {
            query = query.bind(value);
        }
        created = query.fetch_optional(pool).await?.ok_or_else(|| {
            FileSearchError::InvalidRequest("Pagination cursor does not exist in this collection".into())
        })?;
    }
    let forward = ascending == params.before.is_none();
    let (operator, order) = if forward { (">", "ASC") } else { ("<", "DESC") };
    let filter = scope.map_or_else(String::new, |(column, _)| format!(" AND {column} = $4"));
    let sql = format!(
        "SELECT data FROM {table} WHERE ($1 = '' OR created_at {operator} $2 OR (created_at = $2 AND {id} {operator} $1)){filter} ORDER BY created_at {order}, {id} {order} LIMIT $3",
        table = collection.table(),
        id = collection.id()
    );
    let limit = i64::try_from(params.limit.unwrap_or(20) + 1)
        .map_err(|_| FileSearchError::InvalidRequest("Invalid page size".into()))?;
    let mut query = sqlx::query_scalar(&sql).bind(cursor).bind(created).bind(limit);
    if let Some((_, value)) = scope {
        query = query.bind(value);
    }
    Ok(query.fetch_all(pool).await?)
}

pub(crate) async fn has_chunks(pool: &DbPool, store_ids: &[String]) -> Result<bool, sqlx::Error> {
    let placeholders = in_placeholders(store_ids.len());
    let sql = format!("SELECT 1 FROM file_search_chunks WHERE store_id IN ({placeholders}) LIMIT 1");
    let mut query = sqlx::query_scalar::<_, i64>(&sql);
    for id in store_ids {
        query = query.bind(id);
    }
    Ok(query.fetch_optional(pool).await?.is_some())
}

pub(crate) async fn chunks_with_limit(
    pool: &DbPool,
    store_ids: &[String],
    max_bytes: i64,
) -> Result<Vec<StoredChunk>, FileSearchError> {
    let placeholders = in_placeholders(store_ids.len());
    let sql = format!(
        "SELECT data FROM file_search_chunks WHERE store_id IN ({placeholders}) \
         ORDER BY store_id, file_id, chunk_index"
    );
    let mut query = sqlx::query_scalar::<_, String>(&sql);
    for id in store_ids {
        query = query.bind(id);
    }
    let mut rows = query.fetch(pool);
    let mut chunks = Vec::new();
    let mut total_bytes = 0usize;
    while let Some(data) = rows.try_next().await? {
        total_bytes = total_bytes.saturating_add(data.len());
        if i64::try_from(total_bytes).unwrap_or(i64::MAX) > max_bytes
            || i64::try_from(chunks.len()).unwrap_or(i64::MAX) >= MAX_CORPUS_CHUNKS
        {
            return Err(FileSearchError::Unavailable(
                "Selected corpus exceeds the exact retrieval capacity; search fewer vector stores or files".into(),
            ));
        }
        chunks.push(serde_json::from_str(&data)?);
    }
    Ok(chunks)
}
