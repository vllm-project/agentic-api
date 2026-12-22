use super::*;
use crate::storage::models::agent_session;
use crate::storage::{ConversationStore, create_pool_with_schema};
use std::collections::BTreeMap;
use std::sync::Arc;

#[tokio::test]
async fn admission_retries_and_completion_keep_one_atomic_history() {
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    admission_contract(pool).await;
}

async fn admission_contract(pool: Arc<DbPool>) {
    let conversation = ConversationStore::new(pool.clone())
        .create("owner", &BTreeMap::new(), &[])
        .await
        .unwrap();
    agent_session::create(&pool, "sess_test", "owner", &conversation.conversation_id, 1, "initial")
        .await
        .unwrap();
    let request = |tenant| RequestAdmission {
        id: "input_test",
        session: "sess_test",
        tenant,
        revision: 0,
        key: "key",
        payload: Some("event"),
        cancel: false,
        snapshot: "running",
        turn: Some(("turn_test", 1, "queued")),
    };
    assert_eq!(admit(&pool, request("other")).await.unwrap(), Admission::Retry);
    assert_eq!(admit(&pool, request("owner")).await.unwrap(), Admission::Accepted);
    assert_eq!(admit(&pool, request("owner")).await.unwrap(), Admission::Duplicate);
    assert_eq!(pending(&pool, "sess_test").await.unwrap().len(), 1);
    agent_session::write_item(&pool, "msg_test", "sess_test", "turn_test", false)
        .await
        .unwrap();
    let completion = || TurnCompletion {
        session: "sess_test",
        tenant: "owner",
        revision: 1,
        snapshot: "idle",
        turn_id: "turn_test",
        turn_snapshot: "completed",
    };
    assert!(!finish_if_empty(&pool, completion()).await.unwrap());
    assert_eq!(
        agent_session::get(&pool, "sess_test", "owner")
            .await
            .unwrap()
            .unwrap()
            .snapshot,
        "running"
    );
    assert!(
        agent_session::items(&pool, "sess_test", false)
            .await
            .unwrap()
            .is_empty()
    );
    acknowledge(&pool, "input_test").await.unwrap();
    assert!(finish_if_empty(&pool, completion()).await.unwrap());
    assert_eq!(agent_session::items(&pool, "sess_test", false).await.unwrap().len(), 1);
    assert_eq!(
        agent_session::turns(&pool, "sess_test").await.unwrap()[0].snapshot,
        "completed"
    );
    assert!(admitted(&pool, "sess_test", "key").await.unwrap());
    agent_session::delete(&pool, "sess_test", "owner").await.unwrap();
    assert!(!admitted(&pool, "sess_test", "key").await.unwrap());
    assert!(agent_session::turns(&pool, "sess_test").await.unwrap().is_empty());
}

#[tokio::test]
async fn failed_admission_does_not_leave_a_turn_or_queue_record() {
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    rollback_contract(pool).await;
}

async fn rollback_contract(pool: Arc<DbPool>) {
    let conversation = ConversationStore::new(pool.clone())
        .create("owner", &BTreeMap::new(), &[])
        .await
        .unwrap();
    agent_session::create(&pool, "sess_test", "owner", &conversation.conversation_id, 1, "initial")
        .await
        .unwrap();
    // The duplicate primary key fails after the parent update; all writes must roll back.
    agent_session::write_turn(&pool, "turn_test", "sess_test", 1, "existing")
        .await
        .unwrap();
    let request = RequestAdmission {
        id: "input_test",
        session: "sess_test",
        tenant: "owner",
        revision: 0,
        key: "key",
        payload: Some("event"),
        cancel: false,
        snapshot: "running",
        turn: Some(("turn_test", 1, "new")),
    };
    assert!(admit(&pool, request).await.is_err());
    assert!(pending(&pool, "sess_test").await.unwrap().is_empty());
    let session = agent_session::get(&pool, "sess_test", "owner").await.unwrap().unwrap();
    assert_eq!(session.revision, 0);
    assert_eq!(session.snapshot, "initial");
    assert_eq!(
        agent_session::turns(&pool, "sess_test").await.unwrap()[0].snapshot,
        "existing"
    );
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL pointing to an isolated PostgreSQL database"]
async fn postgres_session_admission_and_completion() {
    let url = std::env::var("TEST_POSTGRES_URL").unwrap();
    let pool = create_pool_with_schema(Some(&url)).await.unwrap();
    sqlx::query("DELETE FROM agent_sessions WHERE id = 'sess_test'")
        .execute(pool.as_ref())
        .await
        .unwrap();
    admission_contract(pool.clone()).await;
    sqlx::query("DELETE FROM agent_sessions WHERE id = 'sess_test'")
        .execute(pool.as_ref())
        .await
        .unwrap();
    rollback_contract(pool.clone()).await;
    sqlx::query("DELETE FROM agent_sessions WHERE id = 'sess_test'")
        .execute(pool.as_ref())
        .await
        .unwrap();
}
