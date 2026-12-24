//! Persistence availability probes.

use super::{DatabaseBackend, DbPool, DbResult};
use crate::storage::models::Item;

pub(super) async fn postgres_sequence_index_ready<'e, E>(executor: E) -> DbResult<bool>
where
    E: sqlx::Executor<'e, Database = sqlx::Any>,
{
    sqlx::query_scalar(
        "WITH required(index_name, columns) AS (VALUES \
             ('idx_items_conversation_id', '%(conversation_id, seq)'), \
             ('idx_items_session_sequence', '%(session_id, seq)') \
         ) SELECT COUNT(*) = 2 FROM required WHERE EXISTS ( \
             SELECT 1 \
             FROM pg_index index_metadata \
             JOIN pg_class index_relation ON index_relation.oid = index_metadata.indexrelid \
             JOIN pg_class table_relation ON table_relation.oid = index_metadata.indrelid \
             WHERE table_relation.relname = 'items' \
             AND pg_table_is_visible(table_relation.oid) \
             AND index_relation.relname = required.index_name \
             AND index_metadata.indisvalid \
             AND index_metadata.indisready \
             AND index_metadata.indisunique \
             AND pg_get_indexdef(index_metadata.indexrelid) LIKE required.columns \
         )",
    )
    .fetch_one(executor)
    .await
}

pub(crate) async fn verify_persistence_writable(pool: &DbPool) -> DbResult<()> {
    verify_persistence_ready(pool).await?;
    let mut transaction = pool.begin().await?;
    let probe_result = async {
        let suffix = uuid::Uuid::now_v7().simple();
        let conversation_id = format!("conv_readiness_{suffix}");
        let item_id = format!("item_readiness_{suffix}");
        let response_id = format!("resp_readiness_{suffix}");
        let created_at = crate::utils::common::utcnow_str();
        sqlx::query("INSERT INTO conversations (id, created_at) VALUES ($1, $2)")
            .bind(&conversation_id)
            .bind(created_at)
            .execute(&mut *transaction)
            .await?;
        crate::storage::models::conversation::lock_in_tx(&mut transaction, &conversation_id).await?;
        crate::storage::models::item::create_in_tx(
            &mut transaction,
            vec![Item {
                id: item_id.clone(),
                public_id: item_id.clone(),
                metadata: r#"{"kind":"input"}"#.to_owned(),
                data: "{}".to_owned(),
                created_at,
                conversation_id: None,
                seq: None,
                session_id: None,
                turn_id: None,
                agent_id: None,
                session_visibility: None,
                tenant_id: None,
            }],
            Some(&conversation_id),
        )
        .await
        .map_err(|error| match error {
            crate::storage::StorageError::Database(error) => error,
            other => sqlx::Error::Configuration(Box::new(other)),
        })?;
        crate::storage::models::response::create_in_tx(
            &mut transaction,
            &response_id,
            Some(&conversation_id),
            None,
            Some(&format!("[\"{item_id}\"]")),
            None,
            Some("{}"),
        )
        .await?;
        crate::storage::models::conversation::set_latest_response_in_tx(
            &mut transaction,
            &conversation_id,
            &response_id,
        )
        .await?;
        Ok(())
    }
    .await;
    match probe_result {
        Ok(()) => transaction.rollback().await,
        Err(error) => {
            let _ = transaction.rollback().await;
            Err(error)
        }
    }
}

pub(crate) async fn verify_persistence_ready(pool: &DbPool) -> DbResult<()> {
    let mut connection = pool.acquire().await?;
    match DatabaseBackend::from_connection(&connection) {
        DatabaseBackend::Postgres => {
            let ready: bool = sqlx::query_scalar(REQUIRED_PRIVILEGES_QUERY)
                .fetch_one(&mut *connection)
                .await?;
            if !ready {
                return Err(sqlx::Error::Configuration(
                    "PostgreSQL persistence tables are unavailable, read-only, or missing required privileges".into(),
                ));
            }
        }
        DatabaseBackend::Sqlite => {
            let query_only: i64 = sqlx::query_scalar("PRAGMA query_only")
                .fetch_one(&mut *connection)
                .await?;
            if query_only != 0 {
                return Err(sqlx::Error::Configuration("SQLite persistence is read-only".into()));
            }
            for statement in [
                "SELECT tenant_id, id, created_at, name, metadata FROM agent_history_stores LIMIT 0",
                "SELECT tenant_id, store_id, session_id FROM agent_history_store_sessions LIMIT 0",
                "SELECT id, tenant_id, agent_id, agent_settings, created_at, last_active_at, revision, deleted, status, metadata, required_actions, error, usage, execution_owner, lease_expires_at FROM agent_sessions LIMIT 0",
                "SELECT id, session_id, agent_id, created_at, started_at, completed_at, status, error, usage, execution_metadata FROM agent_session_turns LIMIT 0",
                "SELECT id, session_id, request_key, payload, held, cancel_turn_id FROM agent_session_requests LIMIT 0",
                "SELECT message_id, owner_hash, checkpoint, state, lease_token, lease_until, expires_at FROM message_threads LIMIT 0",
                "SELECT id FROM conversations LIMIT 0",
                "SELECT id, session_id, turn_id, agent_id, session_visibility FROM items LIMIT 0",
                "SELECT id, background_status, background_owner, background_lease_expires_at FROM responses LIMIT 0",
                "SELECT id, created_at, data, content_type, content_base64, purpose FROM file_search_files LIMIT 0",
                "SELECT file_id, owner_token, intent, lease_expires_at FROM file_search_blob_cleanup LIMIT 0",
                "SELECT id, created_at, data, embedding_identity, embedding_dimensions FROM file_search_stores LIMIT 0",
                "SELECT store_id, file_id, created_at, usage_bytes, storage_bytes, data FROM file_search_attachments LIMIT 0",
                "SELECT store_id, file_id, chunk_index, data FROM file_search_chunks LIMIT 0",
                "SELECT id, store_id, file_id, chunk_index, created_at FROM file_search_vec_map LIMIT 0",
            ] {
                sqlx::query(statement).execute(&mut *connection).await?;
            }
        }
        DatabaseBackend::Other => {
            sqlx::query("SELECT 1").execute(&mut *connection).await?;
        }
    }
    Ok(())
}

const REQUIRED_PRIVILEGES_QUERY: &str = "WITH required(table_name, privilege) AS ( \
                     VALUES \
                         ('agent_history_stores', 'SELECT'), \
                         ('agent_history_stores', 'INSERT'), \
                         ('agent_history_stores', 'UPDATE'), \
                         ('agent_history_stores', 'DELETE'), \
                         ('agent_history_store_sessions', 'SELECT'), \
                         ('agent_history_store_sessions', 'INSERT'), \
                         ('agent_history_store_sessions', 'DELETE'), \
                         ('agent_sessions', 'SELECT'), \
                         ('agent_sessions', 'INSERT'), \
                         ('agent_sessions', 'UPDATE'), \
                         ('agent_sessions', 'DELETE'), \
                         ('agent_session_turns', 'SELECT'), \
                         ('agent_session_turns', 'INSERT'), \
                         ('agent_session_turns', 'UPDATE'), \
                         ('agent_session_turns', 'DELETE'), \
                         ('agent_session_requests', 'SELECT'), \
                         ('agent_session_requests', 'INSERT'), \
                         ('agent_session_requests', 'UPDATE'), \
                         ('agent_session_requests', 'DELETE'), \
                         ('message_threads', 'SELECT'), \
                         ('message_threads', 'INSERT'), \
                         ('message_threads', 'UPDATE'), \
                         ('message_threads', 'DELETE'), \
                         ('conversations', 'SELECT'), \
                         ('conversations', 'INSERT'), \
                         ('conversations', 'UPDATE'), \
                         ('items', 'SELECT'), \
                         ('items', 'INSERT'), \
                         ('items', 'UPDATE'), \
                         ('items', 'DELETE'), \
                         ('responses', 'SELECT'), \
                         ('responses', 'INSERT'), \
                         ('responses', 'UPDATE'), \
                         ('file_search_files', 'SELECT'), \
                         ('file_search_files', 'INSERT'), \
                         ('file_search_files', 'DELETE'), \
                         ('file_search_blob_cleanup', 'SELECT'), \
                         ('file_search_blob_cleanup', 'INSERT'), \
                         ('file_search_blob_cleanup', 'UPDATE'), \
                         ('file_search_blob_cleanup', 'DELETE'), \
                         ('file_search_stores', 'SELECT'), \
                         ('file_search_stores', 'INSERT'), \
                         ('file_search_stores', 'UPDATE'), \
                         ('file_search_stores', 'DELETE'), \
                         ('file_search_attachments', 'SELECT'), \
                         ('file_search_attachments', 'INSERT'), \
                         ('file_search_attachments', 'DELETE'), \
                         ('file_search_chunks', 'SELECT'), \
                         ('file_search_chunks', 'INSERT'), \
                         ('file_search_vec_map', 'SELECT'), \
                         ('file_search_vec_map', 'INSERT'), \
                         ('file_search_vec_map', 'DELETE') \
                 ) \
                 SELECT current_setting('transaction_read_only') = 'off' \
                    AND COUNT(table_relation.oid) = 52 \
                    AND COALESCE(BOOL_AND( \
                        has_table_privilege(current_user, table_relation.oid, required.privilege) \
                    ), false) \
                 FROM required \
                 LEFT JOIN pg_class table_relation \
                   ON table_relation.relname = required.table_name \
                  AND table_relation.relkind IN ('r', 'p') \
                  AND pg_table_is_visible(table_relation.oid)";
