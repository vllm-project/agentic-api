//! Conversation context and history.

use sqlx::{FromRow, Row};

use super::super::pool::{DbPool, DbResult, DbTransaction};
use super::item::Item;
use crate::storage::backend::DatabaseBackend;
use crate::utils::common::utcnow_str;

/// Conversation context and history.
///
/// Maps to the `conversations` table and represents a logical conversation
/// containing multiple responses and items.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Conversation {
    /// Unique conversation identifier.
    pub id: String,

    /// Optional metadata as JSON string.
    pub metadata: Option<String>,

    /// Creation timestamp as Unix timestamp in seconds.
    pub created_at: i64,

    /// Response that committed the latest conversation turn.
    pub latest_response_id: Option<String>,

    /// Tenant identifier for multi-tenancy isolation.
    pub tenant_id: Option<String>,
}

/// What rehydration reads from a conversation in one statement.
#[derive(Debug)]
pub struct ConversationHistory {
    /// The response that committed the latest turn, if any.
    pub latest_response_id: Option<String>,
    /// The latest turn's response row; `None` when there is no turn, or the response is missing or belongs to
    /// another conversation.
    pub latest_turn: Option<LatestTurn>,
    /// The conversation's items in sequence order.
    pub items: Vec<Item>,
}

/// The `responses` row that committed a conversation's latest turn, as far as rehydration reads it.
#[derive(Debug)]
pub struct LatestTurn {
    /// Its `metadata` column.
    pub metadata: Option<String>,
}

/// Get what rehydration needs from a tenant-owned conversation in one statement.
///
/// Reading the header and the items in one statement keeps the latest turn consistent with the items. The header
/// row carries the latest turn's `responses.metadata` in the `metadata` column that item
/// rows use for their own. Items are ordered here rather than in SQL so the database does not sort item data.
/// A conversation owned by another tenant is reported as missing, and only its own tenant's response can be its
/// latest turn.
///
/// # Errors
/// Returns `DbResult::Err` if the database query fails.
pub async fn get_with_items(pool: &DbPool, tenant_id: &str, id: &str) -> DbResult<Option<ConversationHistory>> {
    let rows = sqlx::query(
        "SELECT conversations.id AS conversation, conversations.latest_response_id, responses.id AS turn_id, \
                NULL AS id, NULL AS public_id, responses.metadata AS metadata, NULL AS data, \
                NULL AS created_at, NULL AS conversation_id, NULL AS seq, NULL AS tenant_id \
         FROM conversations \
         LEFT JOIN responses ON responses.id = conversations.latest_response_id \
             AND responses.conversation_id = conversations.id \
             AND responses.tenant_id = conversations.tenant_id \
         WHERE conversations.id = $1 AND conversations.tenant_id = $2 \
         UNION ALL \
         SELECT NULL, NULL, NULL, \
                items.id, items.public_id, items.metadata, items.data, \
                items.created_at, items.conversation_id, items.seq, items.tenant_id \
         FROM items \
         JOIN conversations ON conversations.id = items.conversation_id \
         WHERE items.conversation_id = $1 AND conversations.tenant_id = $2",
    )
    .bind(id)
    .bind(tenant_id)
    .fetch_all(pool)
    .await?;
    let mut header = None;
    let mut items = Vec::new();
    for row in &rows {
        // Only the conversation row names the conversation.
        match row.try_get::<Option<String>, _>("conversation")? {
            Some(_) => {
                let latest_turn = row
                    .try_get::<Option<String>, _>("turn_id")?
                    .map(|_| {
                        Ok::<_, sqlx::Error>(LatestTurn {
                            metadata: row.try_get("metadata")?,
                        })
                    })
                    .transpose()?;
                header = Some((row.try_get("latest_response_id")?, latest_turn));
            }
            None => items.push(Item::from_row(row)?),
        }
    }
    let Some((latest_response_id, latest_turn)) = header else {
        return Ok(None);
    };
    items.sort_unstable_by_key(|item| item.seq);
    Ok(Some(ConversationHistory {
        latest_response_id,
        latest_turn,
        items,
    }))
}

/// Locks an existing conversation for the lifetime of the transaction.
///
/// `PostgreSQL` takes a row lock without writing the row. `SQLite` uses a no-op
/// update to acquire its database-wide write lock, which serializes writes
/// across all conversations. Both protect sequence allocation when multiple
/// gateway replicas store turns or change items concurrently, but with different lock granularity.
///
/// # Errors
/// Returns `DbResult::Err` if the database query fails or the conversation does not exist.
pub async fn lock_in_tx(tx: &mut DbTransaction<'_>, id: &str) -> DbResult<Conversation> {
    if DatabaseBackend::from_connection(tx.as_mut()) == DatabaseBackend::Postgres {
        return sqlx::query_as::<_, Conversation>("SELECT * FROM conversations WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut **tx)
            .await;
    }

    let result = sqlx::query("UPDATE conversations SET created_at = created_at WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    if result.rows_affected() == 0 {
        return Err(sqlx::Error::RowNotFound);
    }
    sqlx::query_as::<_, Conversation>("SELECT * FROM conversations WHERE id = $1")
        .bind(id)
        .fetch_one(&mut **tx)
        .await
}

/// Point the conversation at the response that committed its latest turn.
///
/// # Errors
/// Returns `DbResult::Err` if the database update fails or the conversation does not exist.
pub async fn set_latest_response_in_tx(tx: &mut DbTransaction<'_>, id: &str, response_id: &str) -> DbResult<()> {
    let result = sqlx::query("UPDATE conversations SET latest_response_id = $1 WHERE id = $2")
        .bind(response_id)
        .bind(id)
        .execute(&mut **tx)
        .await?;
    if result.rows_affected() == 0 {
        return Err(sqlx::Error::RowNotFound);
    }
    Ok(())
}

/// Create a conversation in the same transaction as its initial items.
///
/// # Errors
/// Returns an error if insertion fails.
pub async fn create_in_tx(
    tx: &mut DbTransaction<'_>,
    id: &str,
    tenant_id: Option<&str>,
    metadata: Option<&str>,
) -> DbResult<Conversation> {
    sqlx::query_as::<_, Conversation>(
        "INSERT INTO conversations (id, tenant_id, metadata, created_at) VALUES ($1, $2, $3, $4) RETURNING *",
    )
    .bind(id)
    .bind(tenant_id)
    .bind(metadata)
    .bind(utcnow_str())
    .fetch_one(&mut **tx)
    .await
}

/// Get a conversation owned by the supplied tenant.
///
/// # Errors
/// Returns an error if the query fails.
pub async fn get_by_tenant(pool: &DbPool, tenant_id: &str, conversation_id: &str) -> DbResult<Option<Conversation>> {
    sqlx::query_as("SELECT * FROM conversations WHERE id = $1 AND tenant_id = $2")
        .bind(conversation_id)
        .bind(tenant_id)
        .fetch_optional(pool)
        .await
}

/// Replace conversation metadata.
///
/// # Errors
/// Returns an error if the query fails or the conversation is not owned by the tenant.
pub async fn update_metadata(
    pool: &DbPool,
    tenant_id: &str,
    conversation_id: &str,
    metadata: &str,
) -> DbResult<Conversation> {
    sqlx::query_as("UPDATE conversations SET metadata = $1 WHERE id = $2 AND tenant_id = $3 RETURNING *")
        .bind(metadata)
        .bind(conversation_id)
        .bind(tenant_id)
        .fetch_one(pool)
        .await
}

/// Delete a locked conversation after its items have been detached.
///
/// # Errors
/// Returns an error if deletion fails.
pub async fn delete_in_tx(tx: &mut DbTransaction<'_>, conversation_id: &str) -> DbResult<()> {
    sqlx::query("DELETE FROM conversations WHERE id = $1")
        .bind(conversation_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

const RECOVERY_BATCH: usize = 900;

/// Select conversations by ID regardless of tenant, for operator recovery.
///
/// # Errors
/// Returns `DbResult::Err` if the database query fails.
pub async fn select_any_tenant_by_ids_in_tx(tx: &mut DbTransaction<'_>, ids: &[String]) -> DbResult<Vec<Conversation>> {
    let mut rows = Vec::new();
    for batch in ids.chunks(RECOVERY_BATCH) {
        let placeholders = (1..=batch.len())
            .map(|index| format!("${index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!("SELECT * FROM conversations WHERE id IN ({placeholders})");
        let mut query = sqlx::query_as::<_, Conversation>(&sql);
        for id in batch {
            query = query.bind(id);
        }
        rows.extend(query.fetch_all(&mut **tx).await?);
    }
    Ok(rows)
}

/// Reassign legacy conversations (`tenant_id` equal to `from` or NULL) to `to`, returning the updated row count.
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
            "UPDATE conversations SET tenant_id = $1 WHERE (tenant_id = $2 OR tenant_id IS NULL) AND id IN ({placeholders})"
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
    fn test_conversation_basic() {
        let conversation = Conversation {
            id: "conv_1".to_string(),
            metadata: None,
            created_at: 1_704_067_200,
            latest_response_id: None,
            tenant_id: None,
        };

        assert_eq!(conversation.id, "conv_1");
        assert!(conversation.metadata.is_none());
        assert_eq!(conversation.created_at, 1_704_067_200);
    }
}
