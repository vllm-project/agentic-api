//! Response CRUD uses existing history rows and foreign-key behavior.

use super::test_support as support;

use agentic_core::types::conversations::ConversationMetadata;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::storage::models::{conversation as conversation_model, response as response_model};
use crate::storage::types::LeaseTiming;
use crate::utils::common::utcnow_millis;
use agentic_core::storage::{
    ConversationStore, DbPool, ResponseCheckpoint, ResponseMetadata, ResponseStore, StorageError,
    create_pool_with_schema,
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
        Some(previous) => Some(store.get(previous).await.expect("parent").into()),
        None => None,
    };
    store
        .persist(
            id,
            parent.as_ref(),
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
    turn(&store, "resp_only", None).await;
    assert_eq!(item_count(&pool).await, 2);

    store.delete("resp_only").await.unwrap();
    assert_eq!(item_count(&pool).await, 2);
    assert!(store.get("resp_only").await.unwrap_err().is_not_found());
    assert!(store.rehydrate("resp_only").await.unwrap_err().is_not_found());
    assert!(store.delete("resp_only").await.unwrap_err().is_not_found());
}

#[tokio::test]
async fn response_deletion_uses_the_callers_transaction() {
    let pool = pool().await;
    let store = ResponseStore::new(Arc::clone(&pool));
    turn(&store, "resp_parent", None).await;
    turn(&store, "resp_child", Some("resp_parent")).await;
    let original = store.get("resp_child").await.unwrap();

    let mut tx = pool.begin().await.unwrap();
    assert!(response_model::delete_in_tx(&mut tx, "resp_parent").await.unwrap());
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
    // `resp_a` and `resp_b` are siblings: both inherit the parent's two rows.
    turn(&store, "resp_parent", None).await;
    turn(&store, "resp_a", Some("resp_parent")).await;
    turn(&store, "resp_b", Some("resp_parent")).await;
    assert_eq!(item_count(&pool).await, 6);

    // OpenAI removes the deleted parent's context from descendant listings and continuations.
    store.delete("resp_parent").await.unwrap();
    assert_eq!(item_count(&pool).await, 6);
    // Deletion only removes response records, preserving all shared item rows.
    store.delete("resp_a").await.unwrap();
    assert_eq!(item_count(&pool).await, 6);
    // The child keeps only its own entries, in order: the deleted parent's inherited rows are removed.
    let (response, listed) = store.rehydrate("resp_b").await.unwrap();
    assert_eq!(response.history_item_ids.len(), 2);
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[1].id(), Some("msg_resp_b"));
    let (_, history) = store.rehydrate("resp_b").await.unwrap();
    assert_eq!(history, vec![message("resp_b"), answer("msg_resp_b")]);
    store.delete("resp_b").await.unwrap();
    assert_eq!(item_count(&pool).await, 6);
}

/// Make a response one that is kept only until `until`, as a finished `store: false` background response is.
async fn retain_until(pool: &DbPool, id: &str, until: i64) {
    sqlx::query("UPDATE responses SET background_retention_ms = 1, background_retained_until = $1 WHERE id = $2")
        .bind(until)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

/// The messages [`turn`] stores for each of `ids`.
fn turns(ids: &[&str]) -> Vec<InOutItem> {
    ids.iter()
        .flat_map(|id| [message(id), answer(&format!("msg_{id}"))])
        .collect()
}

#[tokio::test]
async fn deleting_a_response_past_its_retention_keeps_the_context_its_descendants_inherited() {
    let pool = pool().await;
    let store = ResponseStore::new(Arc::clone(&pool));
    let chain = [
        "resp_first",
        "resp_gone_1",
        "resp_gone_2",
        "resp_child",
        "resp_grandchild",
    ];
    let mut previous = None;
    for id in chain {
        turn(&store, id, previous).await;
        previous = Some(id);
    }
    retain_until(&pool, "resp_gone_1", 1).await;
    retain_until(&pool, "resp_gone_2", 2).await;
    assert_eq!(store.delete_past_retention(2, 100).await.unwrap(), 2);
    for (id, history) in [("resp_child", &chain[..4]), ("resp_grandchild", &chain[..])] {
        assert_eq!(store.rehydrate(id).await.unwrap().1, turns(history), "{id}");
    }

    // The client's own deletion of an earlier response still reaches past the missing ones.
    store.delete("resp_first").await.unwrap();
    for (id, history) in [("resp_child", &chain[1..4]), ("resp_grandchild", &chain[1..])] {
        assert_eq!(store.rehydrate(id).await.unwrap().1, turns(history), "{id}");
    }
    // Descendants of a first response that is deleted this way become first themselves.
    retain_until(&pool, "resp_child", 1).await;
    assert_eq!(store.delete_past_retention(2, 100).await.unwrap(), 1);
    let (_, history) = store.rehydrate("resp_grandchild").await.unwrap();
    assert_eq!(history, turns(&chain[1..]));
    assert_eq!(store.get("resp_grandchild").await.unwrap().previous_response_id, None);
}

#[tokio::test]
async fn a_running_turn_holds_the_parent_whose_retention_ended() {
    const SHORT: LeaseTiming = LeaseTiming {
        lease: Duration::from_millis(300),
        renew_every: Duration::from_millis(50),
    };
    let pool = pool().await;
    let store = ResponseStore::new(Arc::clone(&pool)).with_hold_timing(SHORT);
    // Another instance over the same database runs maintenance.
    let other = ResponseStore::new(Arc::clone(&pool));
    let delete_past_retention = async || other.delete_past_retention(utcnow_millis(), 100).await.unwrap();
    turn(&store, "resp_first", None).await;
    turn(&store, "resp_parent", Some("resp_first")).await;
    retain_until(&pool, "resp_parent", i64::MAX).await;
    let (parent, _) = store.rehydrate("resp_parent").await.unwrap();
    let persist = async |id: &str, parent: &ResponseCheckpoint| {
        store
            .persist(
                id,
                Some(parent),
                vec![message(id), answer(&format!("msg_{id}"))],
                None,
                &ResponseMetadata::default(),
            )
            .await
    };

    // Maintenance keeps the parent, hidden, for as long as the turn runs: here, for several leases.
    retain_until(&pool, "resp_parent", 1).await;
    let started = Instant::now();
    while started.elapsed() < SHORT.lease * 4 {
        assert_eq!(delete_past_retention().await, 0);
        assert!(store.get("resp_parent").await.unwrap_err().is_not_found());
        tokio::time::sleep(SHORT.renew_every).await;
    }
    persist("resp_child", &parent).await.unwrap();
    let (_, history) = store.rehydrate("resp_child").await.unwrap();
    assert_eq!(history, turns(&["resp_first", "resp_parent", "resp_child"]));

    // What the client deleted meanwhile is still not restored.
    store.delete("resp_first").await.unwrap();
    persist("resp_later", &parent).await.unwrap();
    let (_, history) = store.rehydrate("resp_later").await.unwrap();
    assert_eq!(history, turns(&["resp_parent", "resp_later"]));

    // The last turn to finish lets maintenance delete the parent, after which nothing extends it.
    let last = parent.clone();
    let stale = ResponseCheckpoint {
        hold: None,
        ..parent.clone()
    };
    drop(parent);
    tokio::time::sleep(SHORT.lease * 2).await;
    assert_eq!(delete_past_retention().await, 0);
    drop(last);
    tokio::time::timeout(Duration::from_secs(10), async {
        while delete_past_retention().await == 0 {
            tokio::time::sleep(SHORT.renew_every).await;
        }
    })
    .await
    .expect("the hold lapses");
    assert!(persist("resp_too_late", &stale).await.unwrap_err().is_not_found());
}

#[tokio::test]
async fn only_a_temporary_response_is_held_and_a_longer_hold_is_kept() {
    let pool = pool().await;
    let store = ResponseStore::new(Arc::clone(&pool));
    turn(&store, "resp_stored", None).await;
    turn(&store, "resp_temporary", None).await;
    retain_until(&pool, "resp_temporary", i64::MAX).await;
    let held_until = async |id: &str| -> Option<i64> {
        sqlx::query_scalar("SELECT background_held_until FROM responses WHERE id = $1")
            .bind(id.to_owned())
            .fetch_one(pool.as_ref())
            .await
            .unwrap()
    };

    assert!(store.rehydrate("resp_stored").await.unwrap().0.hold.is_none());
    assert_eq!(held_until("resp_stored").await, None);

    let hour = Duration::from_hours(1);
    let before = utcnow_millis();
    store.hold_for("resp_temporary", hour).await.unwrap();
    let held = held_until("resp_temporary").await.unwrap();
    assert!((before + 3_600_000..=utcnow_millis() + 3_600_000).contains(&held));
    assert!(store.rehydrate("resp_temporary").await.unwrap().0.hold.is_some());
    assert_eq!(held_until("resp_temporary").await, Some(held));
    assert!(store.hold_for("resp_gone", hour).await.unwrap_err().is_not_found());
}

#[tokio::test]
async fn deleting_a_conversation_latest_response_clears_its_pointer_and_keeps_items() {
    let pool = pool().await;
    let conversations = ConversationStore::new(Arc::clone(&pool));
    let responses = ResponseStore::new(Arc::clone(&pool));
    let conversation = conversations
        .create("default_tenant", &ConversationMetadata::new(), &[])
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
