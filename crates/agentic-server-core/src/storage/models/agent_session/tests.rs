use super::*;
use crate::storage::create_pool_with_schema;
use crate::storage::models::item;
use std::slice;
use std::sync::Arc;
fn state(tenant: &str, revision: i64, status: &str) -> AgentSession {
    AgentSession {
        id: "sess_test".into(),
        tenant_id: tenant.into(),
        created_at: 1,
        revision,
        deleted: 0,
        record_type: AgentRecordType::Session,
        store_name: None,
        store_members: None,
        active_history_store: None,
        agent_id: Some("agent_test".into()),
        agent_settings: Some("{}".into()),
        last_active_at: Some(1),
        status: Some(status.into()),
        metadata: "{}".into(),
        required_actions: Some("[]".into()),
        error: None,
        usage: None,
    }
}

async fn create(pool: &DbPool) {
    let mut tx = pool.begin().await.unwrap();
    create_in_tx(&mut tx, &state("owner", 0, "idle")).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn item_ownership_is_exclusive_on_insert_and_update() {
    ownership_contract(create_pool_with_schema(Some("sqlite::memory:")).await.unwrap()).await;
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL pointing to an isolated PostgreSQL database"]
async fn postgres_item_ownership_is_exclusive_on_insert_and_update() {
    let url = std::env::var("TEST_POSTGRES_URL").unwrap();
    ownership_contract(create_pool_with_schema(Some(&url)).await.unwrap()).await;
}

async fn ownership_contract(pool: Arc<DbPool>) {
    create(&pool).await;
    let conversation = format!("conv_ownership_{}", uuid::Uuid::now_v7());
    sqlx::query("INSERT INTO conversations (id, created_at, tenant_id) VALUES ($1, 1, 'owner')")
        .bind(&conversation)
        .execute(pool.as_ref())
        .await
        .unwrap();
    for (session, conv) in [
        (None, None),
        (Some("sess_test"), None),
        (None, Some(conversation.as_str())),
    ] {
        let id = format!("item_ownership_{}", uuid::Uuid::now_v7());
        sqlx::query("INSERT INTO items (id, public_id, metadata, data, created_at, conversation_id, session_id, tenant_id) VALUES ($1, $1, '{}', '{}', 1, $2, $3, 'owner')")
            .bind(&id).bind(conv).bind(session).execute(pool.as_ref()).await.unwrap();
        let ids = slice::from_ref(&id);
        assert_eq!(
            item::get_tenant_items_by_public_id(&pool, "owner", ids)
                .await
                .unwrap()
                .len(),
            usize::from(session.is_none())
        );
        assert_eq!(
            item::get_items_by_public_id(&pool, ids).await.unwrap().len(),
            usize::from(session.is_none())
        );
        assert!(
            item::get_tenant_items_by_public_id(&pool, "other", ids)
                .await
                .unwrap()
                .is_empty()
        );
        let error = sqlx::query("UPDATE items SET session_id = 'sess_test', conversation_id = $1 WHERE id = $2")
            .bind(&conversation)
            .bind(&id)
            .execute(pool.as_ref())
            .await
            .unwrap_err();
        assert!(
            error
                .as_database_error()
                .unwrap()
                .message()
                .to_lowercase()
                .contains("check"),
            "{error}"
        );
        sqlx::query("DELETE FROM items WHERE id = $1")
            .bind(&id)
            .execute(pool.as_ref())
            .await
            .unwrap();
    }
    let id = format!("item_ownership_{}", uuid::Uuid::now_v7());
    let error = sqlx::query("INSERT INTO items (id, public_id, metadata, data, created_at, conversation_id, session_id) VALUES ($1, $1, '{}', '{}', 1, $2, 'sess_test')")
        .bind(&id).bind(&conversation).execute(pool.as_ref()).await.unwrap_err();
    assert!(
        error
            .as_database_error()
            .unwrap()
            .message()
            .to_lowercase()
            .contains("check"),
        "{error}"
    );
    sqlx::query("DELETE FROM conversations WHERE id = $1")
        .bind(&conversation)
        .execute(pool.as_ref())
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    discard_in_tx(&mut tx, "sess_test", "owner").await.unwrap();
    tx.commit().await.unwrap();
}
