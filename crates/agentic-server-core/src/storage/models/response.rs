//! LLM API response stored in the database.

use super::super::pool::{DbResult, DbTransaction};
use crate::utils::common::utcnow_str;

/// LLM API response stored in the database.
///
/// Maps to the `responses` table and represents a single API response
/// with its metadata and history chain.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Response {
    /// Unique response identifier.
    pub id: String,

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

/// Create a response in a transaction and return it.
///
/// # Errors
/// Returns `DbResult::Err` if the database insertion fails.
pub async fn create_in_tx(
    tx: &mut DbTransaction<'_>,
    id: &str,
    conversation_id: Option<&str>,
    previous_response_id: Option<&str>,
    history_item_ids: Option<&str>,
    snapshot: Option<&str>,
    metadata: Option<&str>,
) -> DbResult<Response> {
    let now = utcnow_str();
    sqlx::query_as::<_, Response>(
        "INSERT INTO responses \
         (id, conversation_id, previous_response_id, history_item_ids, snapshot, metadata, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING *",
    )
    .bind(id)
    .bind(conversation_id)
    .bind(previous_response_id)
    .bind(history_item_ids)
    .bind(snapshot)
    .bind(metadata)
    .bind(now)
    .fetch_one(&mut **tx)
    .await
}

/// Get a response by ID through a pool or the caller's transaction.
///
/// # Errors
/// Returns `DbResult::Err` if the database query fails.
pub async fn get<'e, E>(executor: E, id: &str) -> DbResult<Option<Response>>
where
    E: sqlx::Executor<'e, Database = sqlx::Any>,
{
    sqlx::query_as::<_, Response>("SELECT * FROM responses WHERE id = $1")
        .bind(id)
        .fetch_optional(executor)
        .await
}

/// List responses whose `previous_response_id` equals `parent_id`, ordered by ID.
///
/// # Errors
/// Returns `DbResult::Err` if the database query fails.
pub async fn list_children_in_tx(tx: &mut DbTransaction<'_>, parent_id: &str) -> DbResult<Vec<Response>> {
    sqlx::query_as::<_, Response>("SELECT * FROM responses WHERE previous_response_id = $1 ORDER BY id")
        .bind(parent_id)
        .fetch_all(&mut **tx)
        .await
}

/// Update a response's stored `history_item_ids` JSON array inside a transaction.
///
/// # Errors
/// Returns `DbResult::Err` if the database update fails.
pub async fn update_history_item_ids_in_tx(
    tx: &mut DbTransaction<'_>,
    id: &str,
    history_item_ids: &str,
) -> DbResult<()> {
    sqlx::query("UPDATE responses SET history_item_ids = $1 WHERE id = $2")
        .bind(history_item_ids)
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Delete a single response row. Returns whether a row existed.
///
/// # Errors
/// Returns `DbResult::Err` if the database deletion fails.
pub async fn delete<'e, E>(executor: E, id: &str) -> DbResult<bool>
where
    E: sqlx::Executor<'e, Database = sqlx::Any>,
{
    let result = sqlx::query("DELETE FROM responses WHERE id = $1")
        .bind(id)
        .execute(executor)
        .await?;
    Ok(result.rows_affected() > 0)
}

impl Response {
    /// Deserialize history references, treating only SQL NULL as legacy empty history.
    ///
    /// # Errors
    /// Returns an error for malformed JSON or a value other than an array of strings.
    pub fn history_item_ids_vec(&self) -> Result<Vec<String>, serde_json::Error> {
        self.history_item_ids
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map(Option::unwrap_or_default)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_response_history_ids_empty() {
        let response = Response {
            id: "test".to_string(),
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
