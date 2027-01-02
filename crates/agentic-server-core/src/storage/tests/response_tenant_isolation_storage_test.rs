//! Stored responses belong to the tenant that created them.

use super::test_support as support;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use agentic_core::storage::{
    ConversationStore, DbPool, QueuedTurn, ResponseCheckpoint, ResponseMetadata, ResponseStore, create_pool,
    create_pool_with_schema, reassign_legacy_tenant,
};
use agentic_core::types::conversations::ConversationMetadata;
use agentic_core::types::io::{InOutItem, ItemOrder};
use agentic_core::types::request_response::ResponsePayload;
use serde_json::json;
use support::persist_turn;

use crate::storage::models::background::Claim;

static COUNTER: AtomicU64 = AtomicU64::new(0);

async fn pool() -> Arc<DbPool> {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let url = format!("sqlite:file:response_tenant_isolation_{id}?mode=memory&cache=shared");
    create_pool_with_schema(Some(&url)).await.unwrap()
}

fn message(text: &str) -> InOutItem {
    InOutItem::Input(serde_json::from_value(json!({"type": "message", "role": "user", "content": text})).unwrap())
}

async fn stored(store: &ResponseStore, tenant_id: &str, response_id: &str) {
    store
        .persist(
            tenant_id,
            response_id,
            None,
            vec![message(response_id)],
            None,
            &ResponseMetadata::default(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn another_tenant_cannot_read_or_delete_a_stored_response() {
    let pool = pool().await;
    let store = ResponseStore::new(Arc::clone(&pool));
    stored(&store, "tenant_a", "resp_owned").await;

    assert!(store.get("tenant_b", "resp_owned").await.unwrap_err().is_not_found());
    assert!(
        store
            .get_snapshot("tenant_b", "resp_owned")
            .await
            .unwrap_err()
            .is_not_found()
    );
    assert!(
        store
            .get_input_items("tenant_b", "resp_owned")
            .await
            .unwrap_err()
            .is_not_found()
    );
    assert!(
        store
            .rehydrate("tenant_b", "resp_owned")
            .await
            .unwrap_err()
            .is_not_found()
    );
    // A refused delete leaves the owner's row untouched.
    assert!(store.delete("tenant_b", "resp_owned").await.unwrap_err().is_not_found());
    store.get("tenant_a", "resp_owned").await.unwrap();

    store.delete("tenant_a", "resp_owned").await.unwrap();
    assert!(store.get("tenant_a", "resp_owned").await.unwrap_err().is_not_found());
}

#[tokio::test]
async fn a_child_cannot_extend_another_tenants_response() {
    let pool = pool().await;
    let store = ResponseStore::new(Arc::clone(&pool));
    stored(&store, "tenant_a", "resp_parent").await;
    let parent = store.get("tenant_a", "resp_parent").await.unwrap().into();

    let error = store
        .persist(
            "tenant_b",
            "resp_child",
            Some(&parent),
            vec![message("child")],
            None,
            &ResponseMetadata::default(),
        )
        .await
        .unwrap_err();
    assert!(error.is_not_found());
    assert!(store.get("tenant_b", "resp_child").await.unwrap_err().is_not_found());
}

#[tokio::test]
async fn a_conversation_turn_belongs_to_the_conversations_tenant() {
    let pool = pool().await;
    let conversations = ConversationStore::new(Arc::clone(&pool));
    let responses = ResponseStore::new(Arc::clone(&pool));
    let conversation = conversations
        .create("tenant_a", &ConversationMetadata::new(), &[])
        .await
        .unwrap();
    persist_turn(
        &conversations,
        "tenant_a",
        &conversation.conversation_id,
        "resp_turn",
        vec![message("turn")],
        &ResponseMetadata::default(),
    )
    .await
    .unwrap();

    responses.get("tenant_a", "resp_turn").await.unwrap();
    assert!(responses.get("tenant_b", "resp_turn").await.unwrap_err().is_not_found());
}

#[tokio::test]
async fn a_conversation_is_rehydrated_and_persisted_only_by_its_tenant() {
    let pool = pool().await;
    let conversations = ConversationStore::new(Arc::clone(&pool));
    let responses = ResponseStore::new(Arc::clone(&pool));
    let conversation = conversations
        .create("tenant_a", &ConversationMetadata::new(), &[])
        .await
        .unwrap();
    let id = conversation.conversation_id.as_str();

    assert!(
        conversations
            .rehydrate("tenant_b", id)
            .await
            .unwrap_err()
            .is_not_found()
    );
    let cross_turn = conversations
        .persist(
            "tenant_b",
            id,
            &ResponseCheckpoint::default(),
            "resp_cross_tenant",
            vec![message("cross tenant")],
            None,
            &ResponseMetadata::default(),
        )
        .await
        .unwrap_err();
    assert!(cross_turn.is_not_found());
    assert!(
        responses
            .get("tenant_b", "resp_cross_tenant")
            .await
            .unwrap_err()
            .is_not_found()
    );
    assert!(conversations.rehydrate("tenant_a", id).await.unwrap().items.is_empty());

    conversations
        .persist(
            "tenant_a",
            id,
            &ResponseCheckpoint::default(),
            "resp_owned_turn",
            vec![message("owned")],
            None,
            &ResponseMetadata::default(),
        )
        .await
        .unwrap();
    assert_eq!(conversations.rehydrate("tenant_a", id).await.unwrap().items.len(), 1);
    assert!(
        conversations
            .rehydrate("tenant_b", id)
            .await
            .unwrap_err()
            .is_not_found()
    );
    assert!(
        responses
            .get("tenant_b", "resp_owned_turn")
            .await
            .unwrap_err()
            .is_not_found()
    );
}

#[tokio::test]
async fn a_background_response_is_recovered_under_its_tenant() {
    let pool = pool().await;
    let store = ResponseStore::new(Arc::clone(&pool));
    let snapshot: ResponsePayload = serde_json::from_value(json!({
        "id": "resp_bg", "object": "response", "created_at": 1, "model": "m", "status": "in_progress",
        "output": [], "background": true
    }))
    .unwrap();
    let turn = QueuedTurn {
        response_id: "resp_bg",
        items: vec![message("bg")],
        snapshot: &snapshot,
        metadata: &ResponseMetadata::default(),
        claim: Claim {
            owner: "owner",
            lease_expires_at: 0,
        },
    };
    store.enqueue_background("tenant_a", None, turn).await.unwrap();

    // Recovery reads the owner from the row so it can read the snapshot it is about to fail.
    let expired = store.expired_background(1, 10).await.unwrap();
    assert!(expired.contains(&("resp_bg".to_owned(), "tenant_a".to_owned())));
    store.get_snapshot("tenant_a", "resp_bg").await.unwrap();
    assert!(
        store
            .get_snapshot("tenant_b", "resp_bg")
            .await
            .unwrap_err()
            .is_not_found()
    );
}

#[tokio::test]
async fn stored_item_ids_resolve_only_within_the_owning_tenant() {
    let pool = pool().await;
    let store = ResponseStore::new(Arc::clone(&pool));
    let item: InOutItem = serde_json::from_value(json!({
        "type": "function_call", "id": "fc_owned", "call_id": "call_owned", "name": "lookup", "arguments": "{}"
    }))
    .unwrap();
    store
        .persist(
            "tenant_a",
            "resp_items",
            None,
            vec![item],
            None,
            &ResponseMetadata::default(),
        )
        .await
        .unwrap();

    let ids = ["fc_owned".to_owned()];
    assert!(
        store
            .get_input_items_by_id("tenant_a", &ids)
            .await
            .unwrap()
            .contains_key("fc_owned")
    );
    assert!(
        store.get_input_items_by_id("tenant_b", &ids).await.unwrap().is_empty(),
        "another tenant cannot resolve the owner's public item ID"
    );
}

async fn legacy_database_before_tenant_scoping() -> Arc<DbPool> {
    let pool = create_pool(Some("sqlite::memory:")).await.unwrap();
    for migration in [
        include_str!("../../../migrations/0001_initial.sql"),
        include_str!("../../../migrations/0002_add_placeholders.sql"),
        include_str!("../../../migrations/0003_index_conversation_sequence.sql"),
        include_str!("../../../migrations/0004_link_conversation_latest_response.sql"),
        include_str!("../../../migrations/0005_conversation_revision.sql"),
        include_str!("../../../migrations/0006_item_references.sql"),
        include_str!("../../../migrations/0007_response_item_public_ids.sql"),
        include_str!("../../../migrations/0008_file_search.sql"),
        include_str!("../../../migrations/0009_typed_item_metadata.sql"),
        include_str!("../../../migrations/0010_drop_conversation_revision.sql"),
        include_str!("../../../migrations/0011_file_search_vec_map.sql"),
        include_str!("../../../migrations/0012_message_threads.sql"),
        include_str!("../../../migrations/0013_file_search_purpose.sql"),
        include_str!("../../../migrations/0014_background_responses.sql"),
        include_str!("../../../migrations/0015_agent_sessions.sql"),
        include_str!("../../../migrations/0016_agent_history_stores.sql"),
        include_str!("../../../migrations/0017_agent_subagents.sql"),
        include_str!("../../../migrations/0018_agent_memory_stores.sql"),
    ] {
        sqlx::raw_sql(migration).execute(pool.as_ref()).await.unwrap();
    }
    pool
}

#[tokio::test]
async fn pre_upgrade_oidc_response_is_recovered_by_operator_reassignment() {
    let pool = legacy_database_before_tenant_scoping().await;
    let store = ResponseStore::new(Arc::clone(&pool));
    let legacy_item: InOutItem = serde_json::from_value(json!({
        "type": "message", "id": "msg_legacy", "role": "user", "content": "written before scoping"
    }))
    .unwrap();
    let snapshot: ResponsePayload = serde_json::from_value(json!({
        "id": "resp_legacy", "object": "response", "created_at": 1, "model": "m", "status": "completed",
        "output": []
    }))
    .unwrap();
    store
        .persist(
            "default_tenant",
            "resp_legacy",
            None,
            vec![legacy_item],
            Some(&snapshot),
            &ResponseMetadata::default(),
        )
        .await
        .unwrap();
    // A pre-upgrade database recorded no owner on responses or their history items.
    sqlx::query("UPDATE responses SET tenant_id = NULL")
        .execute(pool.as_ref())
        .await
        .unwrap();
    sqlx::query("UPDATE items SET tenant_id = NULL")
        .execute(pool.as_ref())
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../migrations/0019_response_tenant_scoping.sql"))
        .execute(pool.as_ref())
        .await
        .unwrap();

    let tenant = agentic_core::types::tenant::principal_tenant_id("https://issuer.example", "user-a");
    assert!(store.get("default_tenant", "resp_legacy").await.is_ok());
    assert!(store.get(&tenant, "resp_legacy").await.unwrap_err().is_not_found());

    let moved = reassign_legacy_tenant(&pool, &tenant, &["resp_legacy".to_owned()], &[])
        .await
        .unwrap()
        .responses;
    assert_eq!(moved, vec!["resp_legacy".to_owned()]);
    assert!(
        store
            .get("default_tenant", "resp_legacy")
            .await
            .unwrap_err()
            .is_not_found()
    );
    assert!(store.get(&tenant, "resp_legacy").await.is_ok());
    assert_eq!(store.rehydrate(&tenant, "resp_legacy").await.unwrap().1.len(), 1);
    let inputs = store.get_input_items(&tenant, "resp_legacy").await.unwrap().unwrap();
    assert_eq!(inputs.len(), 1);
    assert!(
        store
            .get_input_items_by_id(&tenant, &["msg_legacy".to_owned()])
            .await
            .unwrap()
            .contains_key("msg_legacy")
    );

    // The recovered response can be continued under the owning tenant.
    let checkpoint: ResponseCheckpoint = store.get(&tenant, "resp_legacy").await.unwrap().into();
    store
        .persist(
            &tenant,
            "resp_followup",
            Some(&checkpoint),
            vec![message("follow-up")],
            None,
            &ResponseMetadata::default(),
        )
        .await
        .unwrap();
    assert!(store.get(&tenant, "resp_followup").await.is_ok());
}

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn pre_upgrade_oidc_conversation_is_recovered_by_operator_reassignment() {
    let pool = legacy_database_before_tenant_scoping().await;
    let conversations = ConversationStore::new(Arc::clone(&pool));
    let responses = ResponseStore::new(Arc::clone(&pool));
    let conversation = conversations
        .create("default_tenant", &ConversationMetadata::new(), &[])
        .await
        .unwrap();
    let conversation_id = conversation.conversation_id.clone();
    let checkpoint = conversations
        .rehydrate("default_tenant", &conversation_id)
        .await
        .unwrap()
        .checkpoint;
    let snapshot: ResponsePayload = serde_json::from_value(json!({
        "id": "resp_turn", "object": "response", "created_at": 1, "model": "m", "status": "completed",
        "output": []
    }))
    .unwrap();
    conversations
        .persist(
            "default_tenant",
            &conversation_id,
            &checkpoint,
            "resp_turn",
            vec![message("legacy turn")],
            Some(&snapshot),
            &ResponseMetadata::default(),
        )
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../migrations/0019_response_tenant_scoping.sql"))
        .execute(pool.as_ref())
        .await
        .unwrap();

    let other_conversation = conversations
        .create("default_tenant", &ConversationMetadata::new(), &[])
        .await
        .unwrap();
    let other_conversation_id = other_conversation.conversation_id.clone();
    persist_turn(
        &conversations,
        "default_tenant",
        &other_conversation_id,
        "resp_other",
        vec![message("other turn")],
        &ResponseMetadata::default(),
    )
    .await
    .unwrap();

    let tenant = agentic_core::types::tenant::principal_tenant_id("https://issuer.example", "user-a");
    assert!(
        conversations
            .retrieve(&tenant, &conversation_id)
            .await
            .unwrap_err()
            .is_not_found()
    );
    assert!(responses.get(&tenant, "resp_turn").await.unwrap_err().is_not_found());
    assert!(
        conversations
            .rehydrate(&tenant, &conversation_id)
            .await
            .unwrap_err()
            .is_not_found()
    );

    let moved = reassign_legacy_tenant(&pool, &tenant, &[], std::slice::from_ref(&conversation_id))
        .await
        .unwrap();
    assert_eq!(moved.conversations, vec![conversation_id.clone()]);
    assert_eq!(moved.responses, vec!["resp_turn".to_owned()]);
    assert!(
        conversations
            .retrieve("default_tenant", &conversation_id)
            .await
            .unwrap_err()
            .is_not_found()
    );
    assert!(
        responses
            .get("default_tenant", "resp_turn")
            .await
            .unwrap_err()
            .is_not_found()
    );
    assert!(conversations.retrieve(&tenant, &conversation_id).await.is_ok());
    assert_eq!(
        conversations
            .rehydrate(&tenant, &conversation_id)
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    assert_eq!(
        conversations
            .list_items(&tenant, &conversation_id, 10, None, ItemOrder::Asc)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(responses.get_snapshot(&tenant, "resp_turn").await.unwrap().is_some());
    // An unrelated legacy conversation stays with the default tenant.
    assert!(
        conversations
            .retrieve("default_tenant", &other_conversation_id)
            .await
            .is_ok()
    );
    assert!(responses.get("default_tenant", "resp_other").await.is_ok());

    // Another tenant still cannot see the recovered conversation or its response.
    let other_tenant = agentic_core::types::tenant::principal_tenant_id("https://issuer.example", "user-b");
    assert!(
        conversations
            .retrieve(&other_tenant, &conversation_id)
            .await
            .unwrap_err()
            .is_not_found()
    );
    assert!(
        responses
            .get(&other_tenant, "resp_turn")
            .await
            .unwrap_err()
            .is_not_found()
    );

    // The owning tenant can continue the recovered conversation.
    let checkpoint = conversations
        .rehydrate(&tenant, &conversation_id)
        .await
        .unwrap()
        .checkpoint;
    conversations
        .persist(
            &tenant,
            &conversation_id,
            &checkpoint,
            "resp_followup",
            vec![message("follow-up")],
            None,
            &ResponseMetadata::default(),
        )
        .await
        .unwrap();
    assert!(responses.get(&tenant, "resp_followup").await.is_ok());
}

#[tokio::test]
async fn reassigning_legacy_conversations_refuses_ineligible_rows() {
    let pool = pool().await;
    let conversations = ConversationStore::new(Arc::clone(&pool));
    assert!(
        reassign_legacy_tenant(&pool, "tenant_a", &[], &[])
            .await
            .unwrap_err()
            .is_validation()
    );
    assert!(
        reassign_legacy_tenant(&pool, "default_tenant", &[], &["conv_any".to_owned()])
            .await
            .unwrap_err()
            .is_validation()
    );
    let error = reassign_legacy_tenant(&pool, "tenant_a", &[], &["conv_missing".to_owned()])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("was not found"));

    let owned = conversations
        .create("tenant_a", &ConversationMetadata::new(), &[])
        .await
        .unwrap();
    let error = reassign_legacy_tenant(&pool, "tenant_b", &[], std::slice::from_ref(&owned.conversation_id))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("owned by another tenant"));

    let legacy = conversations
        .create("default_tenant", &ConversationMetadata::new(), &[])
        .await
        .unwrap();
    let legacy_id = legacy.conversation_id.clone();
    persist_turn(
        &conversations,
        "default_tenant",
        &legacy_id,
        "resp_turn",
        vec![message("turn")],
        &ResponseMetadata::default(),
    )
    .await
    .unwrap();
    let error = reassign_legacy_tenant(&pool, "tenant_a", &["resp_turn".to_owned()], &[])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("belongs to a conversation"));

    sqlx::query("UPDATE responses SET background_status = 'in_progress', background_lease_expires_at = 0 WHERE id = 'resp_turn'")
        .execute(pool.as_ref())
        .await
        .unwrap();
    let error = reassign_legacy_tenant(&pool, "tenant_a", &[], std::slice::from_ref(&legacy_id))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("active background response"));
    sqlx::query(
        "UPDATE responses SET background_status = NULL, background_lease_expires_at = NULL WHERE id = 'resp_turn'",
    )
    .execute(pool.as_ref())
    .await
    .unwrap();

    sqlx::query("UPDATE responses SET tenant_id = 'tenant_b' WHERE id = 'resp_turn'")
        .execute(pool.as_ref())
        .await
        .unwrap();
    let error = reassign_legacy_tenant(&pool, "tenant_a", &[], std::slice::from_ref(&legacy_id))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("outside the conversation"));
    sqlx::query("UPDATE responses SET tenant_id = 'default_tenant' WHERE id = 'resp_turn'")
        .execute(pool.as_ref())
        .await
        .unwrap();

    sqlx::query("UPDATE items SET tenant_id = 'tenant_b' WHERE conversation_id = $1")
        .bind(&legacy_id)
        .execute(pool.as_ref())
        .await
        .unwrap();
    let error = reassign_legacy_tenant(&pool, "tenant_a", &[], std::slice::from_ref(&legacy_id))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("owned by another tenant"));
    sqlx::query("UPDATE items SET tenant_id = 'default_tenant' WHERE conversation_id = $1")
        .bind(&legacy_id)
        .execute(pool.as_ref())
        .await
        .unwrap();
}

#[tokio::test]
async fn reassigning_legacy_responses_moves_the_whole_continuation_chain() {
    let pool = pool().await;
    let store = ResponseStore::new(Arc::clone(&pool));
    stored(&store, "default_tenant", "resp_parent").await;
    let parent: ResponseCheckpoint = store.get("default_tenant", "resp_parent").await.unwrap().into();
    store
        .persist(
            "default_tenant",
            "resp_child",
            Some(&parent),
            vec![message("child")],
            None,
            &ResponseMetadata::default(),
        )
        .await
        .unwrap();

    let moved = reassign_legacy_tenant(&pool, "tenant_a", &["resp_child".to_owned()], &[])
        .await
        .unwrap()
        .responses;
    assert_eq!(moved, vec!["resp_child".to_owned(), "resp_parent".to_owned()]);
    assert!(store.get("tenant_a", "resp_parent").await.is_ok());
    assert!(store.get("tenant_a", "resp_child").await.is_ok());
    assert!(
        store
            .get("default_tenant", "resp_child")
            .await
            .unwrap_err()
            .is_not_found()
    );
}

#[tokio::test]
async fn reassigning_legacy_responses_and_conversations_moves_both_together() {
    let pool = pool().await;
    let responses = ResponseStore::new(Arc::clone(&pool));
    let conversations = ConversationStore::new(Arc::clone(&pool));
    stored(&responses, "default_tenant", "resp_legacy").await;
    let conversation = conversations
        .create("default_tenant", &ConversationMetadata::new(), &[])
        .await
        .unwrap();
    let conversation_id = conversation.conversation_id.clone();
    persist_turn(
        &conversations,
        "default_tenant",
        &conversation_id,
        "resp_turn",
        vec![message("turn")],
        &ResponseMetadata::default(),
    )
    .await
    .unwrap();

    let moved = reassign_legacy_tenant(
        &pool,
        "tenant_a",
        &["resp_legacy".to_owned()],
        std::slice::from_ref(&conversation_id),
    )
    .await
    .unwrap();
    assert_eq!(moved.responses, vec!["resp_legacy".to_owned(), "resp_turn".to_owned()]);
    assert_eq!(moved.conversations, vec![conversation_id.clone()]);
    assert!(responses.get("tenant_a", "resp_legacy").await.is_ok());
    assert!(responses.get("tenant_a", "resp_turn").await.is_ok());
    assert!(conversations.retrieve("tenant_a", &conversation_id).await.is_ok());
    assert!(
        responses
            .get("default_tenant", "resp_legacy")
            .await
            .unwrap_err()
            .is_not_found()
    );
}

#[tokio::test]
async fn reassigning_legacy_responses_refuses_ineligible_rows() {
    let pool = pool().await;
    let store = ResponseStore::new(Arc::clone(&pool));
    assert!(
        reassign_legacy_tenant(&pool, "tenant_a", &[], &[])
            .await
            .unwrap_err()
            .is_validation()
    );
    assert!(
        reassign_legacy_tenant(&pool, "default_tenant", &["resp_any".to_owned()], &[])
            .await
            .unwrap_err()
            .is_validation()
    );

    stored(&store, "tenant_a", "resp_owned").await;
    let error = reassign_legacy_tenant(&pool, "tenant_b", &["resp_owned".to_owned()], &[])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("was not found"));

    let conversations = ConversationStore::new(Arc::clone(&pool));
    let conversation = conversations
        .create("default_tenant", &ConversationMetadata::new(), &[])
        .await
        .unwrap();
    persist_turn(
        &conversations,
        "default_tenant",
        &conversation.conversation_id,
        "resp_turn",
        vec![message("turn")],
        &ResponseMetadata::default(),
    )
    .await
    .unwrap();
    let error = reassign_legacy_tenant(&pool, "tenant_a", &["resp_turn".to_owned()], &[])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("belongs to a conversation"));

    stored(&store, "default_tenant", "resp_active").await;
    sqlx::query("UPDATE responses SET background_status = 'in_progress', background_lease_expires_at = 0 WHERE id = 'resp_active'")
        .execute(pool.as_ref())
        .await
        .unwrap();
    let error = reassign_legacy_tenant(&pool, "tenant_a", &["resp_active".to_owned()], &[])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("active background response"));
}
