//! Accepted session input reuses item rows; turns retain request keys and cancellation state.

use super::{AgentSession, AgentSessionTurn};
use crate::storage::models::item::Item;
use crate::storage::pool::{DbPool, DbResult, DbTransaction};
use sqlx::{Any, Executor};

pub(crate) async fn lock(tx: &mut DbTransaction<'_>, tenant: &str, session: &str) -> DbResult<Option<AgentSession>> {
    sqlx::query_as("UPDATE agent_sessions SET revision = revision WHERE id = $1 AND tenant_id = $2 AND record_type = 'session' AND deleted = 0 RETURNING *")
        .bind(session).bind(tenant).fetch_optional(&mut **tx).await
}

pub(crate) async fn latest_turn(tx: &mut DbTransaction<'_>, session: &str) -> DbResult<AgentSessionTurn> {
    sqlx::query_as("SELECT * FROM agent_session_turns WHERE session_id = $1 AND subagent_id IS NULL ORDER BY created_at DESC, id DESC LIMIT 1")
        .bind(session)
        .fetch_one(&mut **tx)
        .await
}

pub(crate) async fn request_keys<'e, E: Executor<'e, Database = Any>>(
    executor: E,
    session: &str,
) -> DbResult<Vec<String>> {
    sqlx::query_scalar("SELECT request_keys FROM agent_session_turns WHERE session_id = $1")
        .bind(session)
        .fetch_all(executor)
        .await
}

pub(crate) async fn turn_keys(tx: &mut DbTransaction<'_>, turn: &str) -> DbResult<String> {
    sqlx::query_scalar("SELECT request_keys FROM agent_session_turns WHERE id = $1")
        .bind(turn)
        .fetch_one(&mut **tx)
        .await
}

pub(crate) async fn set_keys(tx: &mut DbTransaction<'_>, turn: &str, keys: &str) -> DbResult<()> {
    sqlx::query("UPDATE agent_session_turns SET request_keys = $1 WHERE id = $2")
        .bind(keys)
        .bind(turn)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(crate) async fn set_cancel(tx: &mut DbTransaction<'_>, session: &str, turn: &str, requested: bool) -> DbResult<()> {
    sqlx::query("UPDATE agent_session_turns SET cancel_requested = $1 WHERE session_id = $2 AND id = $3")
        .bind(i64::from(requested))
        .bind(session)
        .bind(turn)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(crate) async fn cancelled<'e, E: Executor<'e, Database = Any>>(
    executor: E,
    session: &str,
    turn: &str,
) -> DbResult<bool> {
    let requested: Option<i64> =
        sqlx::query_scalar("SELECT cancel_requested FROM agent_session_turns WHERE session_id = $1 AND id = $2")
            .bind(session)
            .bind(turn)
            .fetch_optional(executor)
            .await?;
    Ok(requested == Some(1))
}

pub(crate) async fn queued<'e, E: Executor<'e, Database = Any>>(executor: E, session: &str) -> DbResult<Vec<Item>> {
    sqlx::query_as("SELECT * FROM items WHERE session_id = $1 AND session_input_state IS NOT NULL ORDER BY id")
        .bind(session)
        .fetch_all(executor)
        .await
}

pub(crate) async fn has_input(pool: &DbPool, session: &str) -> DbResult<bool> {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM items WHERE session_id = $1 AND session_input_state IS NOT NULL")
            .bind(session)
            .fetch_one(pool)
            .await?;
    Ok(count != 0)
}

pub(crate) async fn queue(tx: &mut DbTransaction<'_>, row: &Item, request: &str) -> DbResult<()> {
    sqlx::query("UPDATE items SET session_id = $1, turn_id = $2, agent_id = $3, tenant_id = $4, session_visibility = 'context', session_input_id = $5, session_input_state = 'queued', seq = NULL WHERE id = $6 AND conversation_id IS NULL")
        .bind(&row.session_id).bind(&row.turn_id).bind(&row.agent_id).bind(&row.tenant_id)
        .bind(request).bind(&row.id).execute(&mut **tx).await?;
    Ok(())
}

pub(crate) async fn hold(tx: &mut DbTransaction<'_>, session: &str, id: &str) -> DbResult<()> {
    sqlx::query("UPDATE items SET session_input_state = 'held' WHERE id = $1 AND session_id = $2 AND session_input_state = 'queued'")
        .bind(id).bind(session).execute(&mut **tx).await?;
    Ok(())
}

pub(crate) async fn publish(tx: &mut DbTransaction<'_>, session: &str, turn: &str, id: &str) -> DbResult<Option<Item>> {
    sqlx::query_as("UPDATE items SET turn_id = $1, session_visibility = 'published', session_input_state = NULL, session_input_id = NULL, seq = (SELECT COALESCE(MAX(seq), -1) + 1 FROM items WHERE session_id = $2) WHERE session_id = $2 AND id = $3 AND session_input_state IS NOT NULL RETURNING *")
        .bind(turn).bind(session).bind(id).fetch_optional(&mut **tx).await
}

pub(crate) async fn discard_input(tx: &mut DbTransaction<'_>, session: &str, id: &str) -> DbResult<()> {
    sqlx::query("DELETE FROM items WHERE session_id = $1 AND id = $2 AND session_input_state IS NOT NULL")
        .bind(session)
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(crate) async fn finish_items(tx: &mut DbTransaction<'_>, turn: &str, hide: bool) -> DbResult<()> {
    sqlx::query(
        "UPDATE items SET session_visibility = $1 WHERE turn_id = $2 AND (session_visibility = 'pending' OR (session_visibility = 'published' AND $1 = 'context'))",
    )
    .bind(if hide { "context" } else { "published" })
    .bind(turn)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
