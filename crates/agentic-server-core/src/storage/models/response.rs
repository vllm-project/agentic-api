//! LLM API response stored in the database.

use std::collections::HashSet;

use super::super::pool::{DbResult, DbTransaction};
use crate::storage::types::response::encode_history;
use crate::utils::common::utcnow_str;

/// LLM API response stored in the database.
///
/// Maps to the `responses` table and represents a single API response
/// with its metadata and history chain.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Response {
    /// Unique response identifier.
    pub id: String,

    /// The tenant that owns this response; `None` only for rows written before tenant scoping.
    pub tenant_id: Option<String>,

    /// Optional conversation this response belongs to.
    pub conversation_id: Option<String>,

    /// Optional reference to previous response for chaining.
    pub previous_response_id: Option<String>,

    /// History item IDs as JSON array string.
    pub history_item_ids: Option<String>,

    /// Response metadata as JSON object string.
    pub metadata: Option<String>,

    /// The response with optional result expansions, as JSON text; absent when it cannot be retrieved.
    pub snapshot: Option<String>,

    /// Creation timestamp as Unix timestamp in seconds.
    pub created_at: i64,
}

/// The columns of a new `responses` row.
#[derive(Debug, Clone, Copy)]
pub struct NewResponse<'a> {
    pub id: &'a str,
    pub tenant_id: &'a str,
    pub conversation_id: Option<&'a str>,
    pub previous_response_id: Option<&'a str>,
    pub history_item_ids: Option<&'a str>,
    pub snapshot: Option<&'a str>,
    pub metadata: Option<&'a str>,
}

/// Create a response in a transaction and return it.
///
/// # Errors
/// Returns `DbResult::Err` if the database insertion fails.
pub async fn create_in_tx(tx: &mut DbTransaction<'_>, row: NewResponse<'_>) -> DbResult<Response> {
    let now = utcnow_str();
    sqlx::query_as::<_, Response>(
        "INSERT INTO responses \
         (id, tenant_id, conversation_id, previous_response_id, history_item_ids, snapshot, metadata, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING *",
    )
    .bind(row.id)
    .bind(row.tenant_id)
    .bind(row.conversation_id)
    .bind(row.previous_response_id)
    .bind(row.history_item_ids)
    .bind(row.snapshot)
    .bind(row.metadata)
    .bind(now)
    .fetch_one(&mut **tx)
    .await
}

/// Get a response by ID and owning tenant through a pool or the caller's transaction.
///
/// A response of another tenant is indistinguishable from an unknown ID.
///
/// # Errors
/// Returns `DbResult::Err` if the database query fails.
pub async fn get<'e, E>(executor: E, tenant_id: &str, id: &str) -> DbResult<Option<Response>>
where
    E: sqlx::Executor<'e, Database = sqlx::Any>,
{
    sqlx::query_as::<_, Response>("SELECT * FROM responses WHERE id = $1 AND tenant_id = $2")
        .bind(id)
        .bind(tenant_id)
        .fetch_optional(executor)
        .await
}

/// Delete a response and remove its inherited context from response-chain descendants.
/// Conversation snapshots and shared item rows are retained.
/// The caller owns the transaction and commits or rolls back all changes together.
///
/// # Errors
/// Returns an error if history is malformed or the transaction fails.
pub async fn delete_in_tx(tx: &mut DbTransaction<'_>, tenant_id: &str, id: &str) -> DbResult<bool> {
    let Some(root) = get(&mut **tx, tenant_id, id).await? else {
        return Ok(false);
    };
    let inherited: HashSet<String> = root
        .history_item_ids_vec()
        .map_err(|error| sqlx::Error::Decode(Box::new(error)))?
        .into_iter()
        .collect();
    let mut parents = vec![root.id];
    while let Some(parent) = parents.pop() {
        let children = sqlx::query_as::<_, Response>(
            "SELECT * FROM responses WHERE previous_response_id = $1 AND tenant_id = $2 ORDER BY id",
        )
        .bind(parent)
        .bind(tenant_id)
        .fetch_all(&mut **tx)
        .await?;
        // Children continue by `previous_response_id`, so none is a conversation turn.
        for child in children {
            let mut ids = child
                .history_item_ids_vec()
                .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
            ids.retain(|id| !inherited.contains(id));
            let json = encode_history(&ids).map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
            sqlx::query("UPDATE responses SET history_item_ids = $1 WHERE id = $2 AND tenant_id = $3")
                .bind(json)
                .bind(&child.id)
                .bind(tenant_id)
                .execute(&mut **tx)
                .await?;
            parents.push(child.id);
        }
    }
    sqlx::query("DELETE FROM responses WHERE id = $1 AND tenant_id = $2")
        .bind(id)
        .bind(tenant_id)
        .execute(&mut **tx)
        .await?;
    Ok(true)
}

const RECOVERY_BATCH: usize = 900;

/// Select responses by ID regardless of tenant, for operator recovery.
///
/// # Errors
/// Returns `DbResult::Err` if the database query fails.
pub async fn select_any_tenant_by_ids_in_tx(tx: &mut DbTransaction<'_>, ids: &[String]) -> DbResult<Vec<Response>> {
    let mut rows = Vec::new();
    for batch in ids.chunks(RECOVERY_BATCH) {
        let placeholders = (1..=batch.len())
            .map(|index| format!("${index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!("SELECT * FROM responses WHERE id IN ({placeholders})");
        let mut query = sqlx::query_as::<_, Response>(&sql);
        for id in batch {
            query = query.bind(id);
        }
        rows.extend(query.fetch_all(&mut **tx).await?);
    }
    Ok(rows)
}

/// Select every response that continues one of `parent_ids`, regardless of tenant.
///
/// # Errors
/// Returns `DbResult::Err` if the database query fails.
pub async fn select_any_tenant_children_in_tx(
    tx: &mut DbTransaction<'_>,
    parent_ids: &[String],
) -> DbResult<Vec<Response>> {
    let mut rows = Vec::new();
    for batch in parent_ids.chunks(RECOVERY_BATCH) {
        let placeholders = (1..=batch.len())
            .map(|index| format!("${index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!("SELECT * FROM responses WHERE previous_response_id IN ({placeholders})");
        let mut query = sqlx::query_as::<_, Response>(&sql);
        for id in batch {
            query = query.bind(id);
        }
        rows.extend(query.fetch_all(&mut **tx).await?);
    }
    Ok(rows)
}

/// Select every response belonging to one of `conversation_ids`, regardless of tenant.
///
/// # Errors
/// Returns `DbResult::Err` if the database query fails.
pub async fn select_any_tenant_by_conversation_ids_in_tx(
    tx: &mut DbTransaction<'_>,
    conversation_ids: &[String],
) -> DbResult<Vec<Response>> {
    let mut rows = Vec::new();
    for batch in conversation_ids.chunks(RECOVERY_BATCH) {
        let placeholders = (1..=batch.len())
            .map(|index| format!("${index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!("SELECT * FROM responses WHERE conversation_id IN ({placeholders})");
        let mut query = sqlx::query_as::<_, Response>(&sql);
        for id in batch {
            query = query.bind(id);
        }
        rows.extend(query.fetch_all(&mut **tx).await?);
    }
    Ok(rows)
}

/// The first active background response among `ids`, if any.
///
/// # Errors
/// Returns `DbResult::Err` if the database query fails.
pub async fn active_background_in_tx(tx: &mut DbTransaction<'_>, ids: &[String]) -> DbResult<Option<String>> {
    for batch in ids.chunks(RECOVERY_BATCH) {
        let placeholders = (1..=batch.len())
            .map(|index| format!("${index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT id FROM responses WHERE id IN ({placeholders}) \
             AND background_status IN ('queued', 'in_progress') LIMIT 1"
        );
        let mut query = sqlx::query_scalar::<_, String>(&sql);
        for id in batch {
            query = query.bind(id);
        }
        if let Some(id) = query.fetch_optional(&mut **tx).await? {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// Reassign legacy responses (`tenant_id` equal to `from` or NULL) to `to`, returning the updated row count.
///
/// # Errors
/// Returns `DbResult::Err` if the database update fails.
pub async fn reassign_legacy_tenant_in_tx(
    tx: &mut DbTransaction<'_>,
    ids: &[String],
    from: &str,
    to: &str,
) -> DbResult<u64> {
    let mut updated = 0;
    for batch in ids.chunks(RECOVERY_BATCH - 2) {
        let placeholders = (3..=batch.len() + 2)
            .map(|index| format!("${index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "UPDATE responses SET tenant_id = $1 WHERE (tenant_id = $2 OR tenant_id IS NULL) AND id IN ({placeholders})"
        );
        let mut query = sqlx::query(&sql).bind(to).bind(from);
        for id in batch {
            query = query.bind(id);
        }
        updated += query.execute(&mut **tx).await?.rows_affected();
    }
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_response_history_ids_empty() {
        let response = Response {
            id: "test".to_string(),
            tenant_id: None,
            conversation_id: None,
            previous_response_id: None,
            history_item_ids: None,
            snapshot: None,
            metadata: None,
            created_at: 1_704_067_200,
        };

        let ids = response.history_item_ids_vec().expect("legacy empty history");
        assert!(ids.is_empty());
    }

    #[test]
    fn test_response_history_ids_valid() {
        let response = Response {
            id: "test".to_string(),
            tenant_id: None,
            conversation_id: None,
            previous_response_id: None,
            history_item_ids: Some(r#"["item_1", "item_2"]"#.to_string()),
            snapshot: None,
            metadata: None,
            created_at: 1_704_067_200,
        };

        let ids = response.history_item_ids_vec().expect("valid history references");
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], "item_1");
    }
}
