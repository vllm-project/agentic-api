//! Operator recovery updates for legacy items.

use super::{DbResult, DbTransaction, MAX_BIND_PARAMETERS};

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
