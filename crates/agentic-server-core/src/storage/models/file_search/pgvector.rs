//! PostgreSQL vector projection and bounded ANN candidates.

use futures::TryStreamExt;
use std::collections::HashSet;

use crate::storage::file_search::{ChunkOrigin, RetrievedChunk};
use crate::storage::{DbPool, schema::pgvector::PgvectorSchema};
mod filter;
use crate::types::file_search::{FileSearchError, PgvectorConfig, PgvectorIndex, SearchFilter, SearchMode, invalid};
use crate::utils::common::utcnow_str;
use filter::{CandidateSql, push_filter};

#[derive(Clone)]
pub(crate) struct PgvectorStorage {
    schema: PgvectorSchema,
    limit: u16,
}

impl PgvectorStorage {
    pub(crate) async fn open(pool: &DbPool, config: &PgvectorConfig) -> Result<Self, FileSearchError> {
        config.validate()?;
        if !matches!(pool.connect_options().database_url.scheme(), "postgres" | "postgresql") {
            return invalid("pgvector requires PostgreSQL");
        }
        let index = Self {
            schema: PgvectorSchema::new(config),
            limit: config.candidate_limit,
        };
        index.schema.ensure_ready(pool).await?;
        Ok(index)
    }

    pub(crate) fn dimensions(&self) -> usize {
        usize::from(self.schema.dimensions())
    }

    pub(crate) async fn candidates(
        &self,
        pool: &DbPool,
        stores: &[String],
        queries: &[String],
        vectors: &[Vec<f64>],
        mode: SearchMode,
        filter: Option<&SearchFilter>,
    ) -> Result<Vec<RetrievedChunk>, FileSearchError> {
        if mode != SearchMode::Keyword && matches!(self.schema.index(), PgvectorIndex::Ivfflat { .. }) {
            self.schema.maintain_index(pool).await?;
        }
        let mut tx = pool.begin().await?;
        configure_candidate_scan(&mut tx, self.schema.index()).await?;
        let mut seen = HashSet::new();
        let mut chunks = Vec::new();
        let mut candidate_bytes = 0usize;
        let mut candidate_count = 0usize;
        for (i, query) in queries.iter().enumerate() {
            for semantic in [true, false] {
                if (semantic && mode == SearchMode::Keyword) || (!semantic && mode == SearchMode::Semantic) {
                    continue;
                }
                let mut sql = CandidateSql::new(
                    "SELECT store_id, file_id, chunk_index, data,
                     (SELECT a.generation FROM file_search_attachments a
                      WHERE a.store_id = file_search_chunks.store_id AND a.file_id = file_search_chunks.file_id)
                     AS generation FROM file_search_pgvector_chunks
                     JOIN file_search_chunks USING (store_id, file_id, chunk_index)
                     WHERE file_search_pgvector_chunks.store_id IN (",
                );
                for (i, store) in stores.iter().enumerate() {
                    if i > 0 {
                        sql.push(", ");
                    }
                    sql.push_bind(store);
                }
                sql.push(") AND file_search_pgvector_chunks.file_id IN (SELECT id FROM file_search_files WHERE expires_at IS NULL OR expires_at > ")
                    .push_bind(utcnow_str().to_string())
                    .push("::bigint)");
                if let Some(filter) = filter {
                    sql.push(" AND ");
                    push_filter(&mut sql, filter)?;
                }
                if semantic {
                    let vector = vectors.get(i).ok_or(FileSearchError::ProviderProtocol)?;
                    validate_vector(vector, self.dimensions())?;
                    let dims = self.schema.dimensions();
                    sql.push(format!(
                        " AND vector_dims(file_search_pgvector_chunks.embedding) = {dims} ORDER BY file_search_pgvector_chunks.embedding::vector({dims}) <=> "
                    ));
                    sql.push("l2_normalize(")
                        .push_bind(serde_json::to_string(vector)?)
                        .push("::vector)");
                } else {
                    let terms = query
                        .split(|character: char| !character.is_alphanumeric())
                        .filter(|term| !term.is_empty())
                        .collect::<Vec<_>>()
                        .join(" | ");
                    if terms.is_empty() {
                        continue;
                    }
                    sql.push(" AND document @@ to_tsquery('simple', ")
                        .push_bind(terms.clone())
                        .push(") ORDER BY ts_rank(document, to_tsquery('simple', ")
                        .push_bind(terms)
                        .push(")) DESC");
                }
                sql.push(format!(" LIMIT {}", self.limit));
                let mut query = sqlx::query_as::<_, (String, String, i64, String, String)>(&sql.text);
                for value in &sql.parameters {
                    query = query.bind(value);
                }
                let mut rows = query.fetch(&mut *tx);
                while let Some((store_id, file_id, chunk_index, data, generation)) = rows.try_next().await? {
                    candidate_bytes = candidate_bytes.saturating_add(data.len());
                    candidate_count += 1;
                    if candidate_bytes > 64 * 1024 * 1024 || candidate_count > 10_000 {
                        return Err(FileSearchError::Unavailable("Indexed candidate union exceeds 64 MiB or 10000 rows; reduce candidate_limit or the number of queries".into()));
                    }
                    let origin = ChunkOrigin {
                        store_id,
                        file_id,
                        chunk_index,
                        generation,
                    };
                    if seen.insert(origin.clone()) {
                        chunks.push(RetrievedChunk {
                            origin,
                            chunk: serde_json::from_str(&data)?,
                        });
                    }
                }
            }
        }
        tx.commit().await?;
        Ok(chunks)
    }
}

async fn configure_candidate_scan(
    connection: &mut sqlx::AnyConnection,
    index: PgvectorIndex,
) -> Result<(), FileSearchError> {
    let settings = match index {
        PgvectorIndex::Hnsw { ef_search, .. } => [
            ("hnsw.ef_search", ef_search.to_string()),
            ("hnsw.iterative_scan", "strict_order".into()),
        ],
        PgvectorIndex::Ivfflat { probes, .. } => [
            ("ivfflat.probes", probes.to_string()),
            ("ivfflat.iterative_scan", "relaxed_order".into()),
        ],
    };
    for (key, value) in settings {
        sqlx::query("SELECT set_config($1, $2, true)")
            .bind(key)
            .bind(value)
            .execute(&mut *connection)
            .await?;
    }
    Ok(())
}

pub(crate) fn validate_vector(vector: &[f64], dimensions: usize) -> Result<(), FileSearchError> {
    if vector.len() != dimensions
        || vector
            .iter()
            .any(|value| !value.is_finite() || value.abs() > f64::from(f32::MAX))
        || !vector.iter().any(|value| value.abs() >= f64::from(f32::MIN_POSITIVE))
    {
        return invalid(
            "pgvector embeddings must match configured dimensions and contain finite, nonzero float32 values",
        );
    }
    Ok(())
}
