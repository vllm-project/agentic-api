//! Response CRUD uses existing history rows and foreign-key behavior.

mod support;

use agentic_core::types::conversations::ConversationMetadata;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use agentic_core::executor::{ExecutorError, ResponseHandler};
use agentic_core::storage::models::{conversation as conversation_model, response as response_model};
use agentic_core::storage::{
    ConversationStore, DbPool, ResponseMetadata, ResponseStore, StorageError, create_pool_with_schema,
};
use agentic_core::types::io::InOutItem;
use serde_json::json;
use support::persist_turn;

static COUNTER: AtomicU64 = AtomicU64::new(0);

async fn pool() -> Arc<DbPool> {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let url = format!("sqlite:file:response_deletion_{id}?mode=memory&cache=shared");
    create_pool_with_schema(Some(&url)).await.unwrap()
}

fn message(text: &str) -> InOutItem {
    InOutItem::Input(serde_json::from_value(json!({"type": "message", "role": "user", "content": text})).unwrap())
}

fn answer(id: &str) -> InOutItem {
    InOutItem::Output(
        serde_json::from_value(
            json!({"type": "message", "id": id, "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": "answer", "annotations": []}]}),
        )
        .unwrap(),
    )
}

async fn item_count(pool: &DbPool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM items")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn turn(store: &ResponseStore, id: &str, previous: Option<&str>) {
    let parent = match previous {
        Some(previous) => Some(store.get(previous).await.expect("parent")),
        None => None,
    };
    let parent = parent
        .as_ref()
        .map(|parent| (parent.response_id.as_str(), parent.history_item_ids.as_slice()));
    store
        .persist(
            id,
            parent,
            vec![message(id), answer(&format!("msg_{id}"))],
            None,
            &ResponseMetadata::default(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn deleting_a_response_removes_the_resource_and_keeps_history_rows() {
    let pool = pool().await;
    let store = ResponseStore::new(Arc::clone(&pool));
    let handler = ResponseHandler::new(store.clone());
    turn(&store, "resp_only", None).await;
    assert_eq!(item_count(&pool).await, 2);

    handler.delete("resp_only").await.unwrap();
    assert_eq!(item_count(&pool).await, 2);
    assert!(store.get("resp_only").await.unwrap_err().is_not_found());
    assert!(store.rehydrate("resp_only").await.unwrap_err().is_not_found());
    assert!(matches!(
        handler.delete("resp_only").await,
        Err(ExecutorError::Storage(error)) if error.is_not_found()
    ));
}

#[tokio::test]
async fn response_deletion_uses_the_callers_transaction() {
    let pool = pool().await;
    let store = ResponseStore::new(Arc::clone(&pool));
    turn(&store, "resp_parent", None).await;
    turn(&store, "resp_child", Some("resp_parent")).await;
    let original = store.get("resp_child").await.unwrap();

    let mut tx = pool.begin().await.unwrap();
    assert!(response_model::delete(&mut *tx, "resp_parent").await.unwrap());
    assert!(response_model::get(&mut *tx, "resp_parent").await.unwrap().is_none());
    let child = response_model::get(&mut *tx, "resp_child").await.unwrap().unwrap();
    assert!(child.previous_response_id.is_none());
    tx.rollback().await.unwrap();

    assert!(store.get("resp_parent").await.is_ok());
    let restored = store.get("resp_child").await.unwrap();
    assert_eq!(restored.previous_response_id, original.previous_response_id);
    assert_eq!(restored.history_item_ids, original.history_item_ids);
    assert_eq!(item_count(&pool).await, 4);
}

#[tokio::test]
async fn deleting_a_parent_removes_its_context_and_preserves_child_history_order() {
    let pool = pool().await;
    let store = ResponseStore::new(Arc::clone(&pool));
    let handler = ResponseHandler::new(store.clone());
    // `resp_a` and `resp_b` are siblings: both inherit the parent's two rows.
    turn(&store, "resp_parent", None).await;
    turn(&store, "resp_a", Some("resp_parent")).await;
    turn(&store, "resp_b", Some("resp_parent")).await;
    assert_eq!(item_count(&pool).await, 6);

    // OpenAI removes the deleted parent's context from descendant listings and continuations.
    handler.delete("resp_parent").await.unwrap();
    assert_eq!(item_count(&pool).await, 6);
    // Deletion only removes response records, preserving all shared item rows.
    handler.delete("resp_a").await.unwrap();
    assert_eq!(item_count(&pool).await, 6);
    // The child keeps only its own entries, in order: the deleted parent's inherited rows are removed.
    let (response, listed) = store.rehydrate("resp_b").await.unwrap();
    assert_eq!(response.history_item_ids.len(), 2);
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[1].id(), Some("msg_resp_b"));
    let (_, history) = store.rehydrate("resp_b").await.unwrap();
    assert_eq!(history, vec![message("resp_b"), answer("msg_resp_b")]);
    handler.delete("resp_b").await.unwrap();
    assert_eq!(item_count(&pool).await, 6);
}

#[tokio::test]
async fn deleting_a_parent_rolls_back_earlier_descendant_updates_on_malformed_descendant() {
    let pool = pool().await;
    let store = ResponseStore::new(Arc::clone(&pool));
    let handler = ResponseHandler::new(store.clone());
    // Direct children `resp_a` and `resp_b` are rewritten before traversing `resp_a`'s malformed child `resp_grandchild`.
    turn(&store, "resp_parent", None).await;
    turn(&store, "resp_a", Some("resp_parent")).await;
    turn(&store, "resp_b", Some("resp_parent")).await;
    turn(&store, "resp_grandchild", Some("resp_a")).await;
    let original_parent = store.get("resp_parent").await.unwrap();
    let original_a = store.get("resp_a").await.unwrap();
    let original_b = store.get("resp_b").await.unwrap();

    sqlx::query("UPDATE responses SET history_item_ids = 'not-json' WHERE id = 'resp_grandchild'")
        .execute(pool.as_ref())
        .await
        .unwrap();

    let error = handler.delete("resp_parent").await.unwrap_err();
    assert!(
        matches!(
            error,
            ExecutorError::Storage(StorageError::InvalidResponseHistory { ref response_id }) if response_id == "resp_grandchild"
        ),
        "unexpected error: {error}"
    );

    let after_parent = store.get("resp_parent").await.unwrap();
    assert_eq!(after_parent.history_item_ids, original_parent.history_item_ids);
    let after_a = store.get("resp_a").await.unwrap();
    assert_eq!(after_a.previous_response_id, original_a.previous_response_id);
    assert_eq!(after_a.history_item_ids, original_a.history_item_ids);
    let after_b = store.get("resp_b").await.unwrap();
    assert_eq!(after_b.previous_response_id, original_b.previous_response_id);
    assert_eq!(after_b.history_item_ids, original_b.history_item_ids);
    assert_eq!(item_count(&pool).await, 8);
}

#[tokio::test]
async fn deleting_a_conversation_latest_response_clears_its_pointer_and_keeps_items() {
    let pool = pool().await;
    let conversations = ConversationStore::new(Arc::clone(&pool));
    let responses = ResponseHandler::new(ResponseStore::new(Arc::clone(&pool)));
    let conversation = conversations
        .create("conv_del", "default_tenant", &ConversationMetadata::new(), &[])
        .await
        .unwrap();
    let id = conversation.conversation_id.as_str();
    for (response, text) in [("resp_first", "first"), ("resp_second", "second")] {
        persist_turn(
            &conversations,
            id,
            response,
            vec![message(text), answer(&format!("msg_{response}"))],
            &ResponseMetadata::default(),
        )
        .await
        .unwrap();
    }
    let latest = |pool: Arc<DbPool>| async move {
        conversation_model::get_with_items(&pool, id)
            .await
            .unwrap()
            .unwrap()
            .latest_response_id
    };
    assert_eq!(latest(Arc::clone(&pool)).await.as_deref(), Some("resp_second"));

    responses.delete("resp_second").await.unwrap();
    assert_eq!(
        latest(Arc::clone(&pool)).await.as_deref(),
        None,
        "the existing foreign key clears the deleted pointer"
    );
    assert_eq!(
        item_count(&pool).await,
        4,
        "conversation items stay with the conversation"
    );

    responses.delete("resp_first").await.unwrap();
    assert_eq!(latest(Arc::clone(&pool)).await, None);
    assert_eq!(item_count(&pool).await, 4);
}

#[tokio::test]
async fn item_lookup_distinguishes_missing_empty_and_invalid_history() {
    let pool = pool().await;
    let store = ResponseStore::new(Arc::clone(&pool));
    assert!(store.rehydrate("resp_missing").await.unwrap_err().is_not_found());
    store
        .persist("resp_empty", None, vec![], None, &ResponseMetadata::default())
        .await
        .unwrap();
    assert!(store.rehydrate("resp_empty").await.unwrap().1.is_empty());
    sqlx::query("UPDATE responses SET history_item_ids = NULL WHERE id = 'resp_empty'")
        .execute(pool.as_ref())
        .await
        .unwrap();
    assert!(store.rehydrate("resp_empty").await.unwrap().1.is_empty());
    for invalid in ["not-json", "null", "{}"] {
        sqlx::query("UPDATE responses SET history_item_ids = $1 WHERE id = 'resp_empty'")
            .bind(invalid)
            .execute(pool.as_ref())
            .await
            .unwrap();
        assert!(matches!(
            store.rehydrate("resp_empty").await,
            Err(StorageError::InvalidResponseHistory { .. })
        ));
    }
    sqlx::query("UPDATE responses SET history_item_ids = '[\"item_missing\"]' WHERE id = 'resp_empty'")
        .execute(pool.as_ref())
        .await
        .unwrap();
    assert!(matches!(
        store.rehydrate("resp_empty").await,
        Err(StorageError::InvalidHistoryItem { .. })
    ));
}
