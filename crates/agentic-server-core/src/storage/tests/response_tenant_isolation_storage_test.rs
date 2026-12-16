//! Stored responses belong to the tenant that created them.

use super::test_support as support;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use agentic_core::storage::{
    ConversationStore, DbPool, QueuedTurn, ResponseMetadata, ResponseStore, create_pool_with_schema,
};
use agentic_core::types::conversations::ConversationMetadata;
use agentic_core::types::io::InOutItem;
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
