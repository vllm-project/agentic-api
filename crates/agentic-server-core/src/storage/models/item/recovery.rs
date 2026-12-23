//! Operator recovery queries that address items regardless of tenant.

use super::{DbResult, DbTransaction, Item, MAX_BIND_PARAMETERS};

/// Select items by row ID regardless of tenant, for operator recovery.
///
/// # Errors
/// Returns `DbResult::Err` if the database query fails.
pub async fn select_any_tenant_by_ids_in_tx(tx: &mut DbTransaction<'_>, ids: &[String]) -> DbResult<Vec<Item>> {
    let mut rows = Vec::new();
    for batch in ids.chunks(MAX_BIND_PARAMETERS) {
        let placeholders = (1..=batch.len())
            .map(|index| format!("${index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!("SELECT * FROM items WHERE id IN ({placeholders})");
        let mut query = sqlx::query_as::<_, Item>(&sql);
        for id in batch {
            query = query.bind(id);
        }
        rows.extend(query.fetch_all(&mut **tx).await?);
    }
    Ok(rows)
}

/// Select every item belonging to one of `conversation_ids`, regardless of tenant.
///
/// # Errors
/// Returns `DbResult::Err` if the database query fails.
pub async fn select_any_tenant_by_conversation_ids_in_tx(
    tx: &mut DbTransaction<'_>,
    conversation_ids: &[String],
) -> DbResult<Vec<Item>> {
    let mut rows = Vec::new();
    for batch in conversation_ids.chunks(MAX_BIND_PARAMETERS) {
        let placeholders = (1..=batch.len())
            .map(|index| format!("${index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!("SELECT * FROM items WHERE conversation_id IN ({placeholders})");
        let mut query = sqlx::query_as::<_, Item>(&sql);
        for id in batch {
            query = query.bind(id);
        }
        rows.extend(query.fetch_all(&mut **tx).await?);
    }
    Ok(rows)
}

/// Reassign legacy items (`tenant_id` equal to `from` or NULL) to `to`, returning the updated row count.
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
    for batch in ids.chunks(MAX_BIND_PARAMETERS - 2) {
        let placeholders = (3..=batch.len() + 2)
            .map(|index| format!("${index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "UPDATE items SET tenant_id = $1 WHERE (tenant_id = $2 OR tenant_id IS NULL) AND id IN ({placeholders})"
        );
        let mut query = sqlx::query(&sql).bind(to).bind(from);
        for id in batch {
            query = query.bind(id);
        }
        updated += query.execute(&mut **tx).await?.rows_affected();
    }
    Ok(updated)
}
