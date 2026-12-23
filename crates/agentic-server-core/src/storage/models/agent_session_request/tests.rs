use super::*;
use crate::storage::create_pool_with_schema;
use crate::storage::models::item;
use std::slice;
use std::sync::Arc;

fn test_claim() -> Claim<'static> {
    Claim {
        owner: "test_owner",
        lease_expires_at: i64::MAX,
    }
}

async fn finish(pool: &DbPool, completion: TurnCompletion<'_>) -> DbResult<bool> {
    let mut tx = pool.begin().await?;
    let finished = finish_in_tx(&mut tx, completion).await?;
    if finished {
        tx.commit().await?;
    }
    Ok(finished)
}

async fn acknowledge(pool: &DbPool, id: &str) {
    let mut tx = pool.begin().await.unwrap();
    acknowledge_in_tx(&mut tx, id, None).await.unwrap();
    tx.commit().await.unwrap();
}

fn state(tenant: &str, revision: i64, status: &str) -> AgentSession {
    AgentSession {
        id: "sess_test".into(),
        tenant_id: tenant.into(),
        created_at: 1,
        revision,
        deleted: 0,
        agent_id: "agent_test".into(),
        agent_settings: "{}".into(),
        last_active_at: 1,
        status: status.into(),
        metadata: "{}".into(),
        required_actions: "[]".into(),
        error: None,
        usage: None,
    }
}

fn turn(id: &str, completed: bool) -> AgentSessionTurn {
    AgentSessionTurn {
        id: id.into(),
        session_id: "sess_test".into(),
        agent_id: "agent_test".into(),
        created_at: 1,
        status: if completed { "completed" } else { "in_progress" }.into(),
        started_at: Some(1),
        completed_at: completed.then_some(2),
        error: None,
        usage: None,
        execution_metadata: None,
    }
}

async fn create(pool: &DbPool) {
    let mut tx = pool.begin().await.unwrap();
    agent_session::create_in_tx(&mut tx, &state("owner", 0, "idle"))
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

fn request<'a>(id: &'a str, state: &'a AgentSession, key: &'a str) -> RequestAdmission<'a> {
    RequestAdmission {
        id,
        state,
        key,
        payload: None,
        cancel: false,
        limited: true,
        turn: None,
        claim: test_claim(),
    }
}

#[tokio::test]
async fn admission_retries_and_completion_keep_one_atomic_history() {
    admission_contract(create_pool_with_schema(Some("sqlite::memory:")).await.unwrap()).await;
}

async fn admission_contract(pool: Arc<DbPool>) {
    create(&pool).await;
    let active_turn = turn("turn_test", false);
    for (tenant, expected) in [
        ("other", Admission::Retry),
        ("owner", Admission::Accepted),
        ("owner", Admission::Duplicate),
    ] {
        assert_eq!(
            admit(
                &pool,
                RequestAdmission {
                    payload: Some("event"),
                    turn: Some(&active_turn),
                    ..request("input_test", &state(tenant, 0, "in_progress"), "key")
                }
            )
            .await
            .unwrap(),
            expected
        );
    }
    assert_eq!(pending(pool.as_ref(), "sess_test").await.unwrap().len(), 1);
    sqlx::query("INSERT INTO items (id, public_id, metadata, data, created_at, tenant_id, session_id, turn_id, agent_id, session_visibility, seq) VALUES ('row_test', 'msg_test', '{}', '{}', 1, 'owner', 'sess_test', 'turn_test', 'agent_test', 'pending', 0)")
        .execute(pool.as_ref()).await.unwrap();
    let idle = state("owner", 1, "idle");
    let terminal = turn("turn_test", true);
    assert!(
        !finish(
            &pool,
            TurnCompletion {
                owner: "test_owner",
                state: &idle,
                turn: &terminal,
                require_empty: true
            }
        )
        .await
        .unwrap()
    );
    assert_eq!(
        agent_session::get(&pool, "sess_test", "owner")
            .await
            .unwrap()
            .unwrap()
            .status,
        "in_progress"
    );
    assert!(item::session_items(&pool, "sess_test", false).await.unwrap().is_empty());
    acknowledge(&pool, "input_test").await;
    assert!(
        finish(
            &pool,
            TurnCompletion {
                owner: "test_owner",
                state: &idle,
                turn: &terminal,
                require_empty: true
            }
        )
        .await
        .unwrap()
    );
    let items = item::session_items(&pool, "sess_test", false).await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].public_id, "msg_test");
    assert!(items[0].conversation_id.is_none());
    assert!(agent_session::get(&pool, "sess_test", "other").await.unwrap().is_none());
    assert_eq!(
        agent_session::turns(&pool, "sess_test").await.unwrap()[0].status,
        "completed"
    );
    assert!(admitted(&pool, "sess_test", "key").await.unwrap());
    agent_session::delete(&pool, "sess_test", "owner").await.unwrap();
    assert!(!admitted(&pool, "sess_test", "key").await.unwrap());
    assert!(item::session_items(&pool, "sess_test", true).await.unwrap().is_empty());
    assert!(agent_session::turns(&pool, "sess_test").await.unwrap().is_empty());
}

#[tokio::test]
async fn failed_admission_does_not_leave_a_turn_or_queue_record() {
    rollback_contract(create_pool_with_schema(Some("sqlite::memory:")).await.unwrap()).await;
}

async fn rollback_contract(pool: Arc<DbPool>) {
    create(&pool).await;
    assert_eq!(
        admit(&pool, request("input_test", &state("owner", 0, "idle"), "existing"))
            .await
            .unwrap(),
        Admission::Accepted
    );
    // The duplicate input primary key fails after the parent update and turn insert.
    assert!(
        admit(
            &pool,
            RequestAdmission {
                payload: Some("event"),
                turn: Some(&turn("turn_test", false)),
                ..request("input_test", &state("owner", 1, "in_progress"), "new")
            }
        )
        .await
        .is_err()
    );
    assert!(pending(pool.as_ref(), "sess_test").await.unwrap().is_empty());
    let session = agent_session::get(&pool, "sess_test", "owner").await.unwrap().unwrap();
    assert_eq!(session.revision, 1);
    assert_eq!(session.status, "idle");
    assert!(agent_session::turns(&pool, "sess_test").await.unwrap().is_empty());
    assert!(!admitted(&pool, "sess_test", "new").await.unwrap());
}

#[tokio::test]
async fn late_cancel_is_retired_with_its_turn_without_dropping_queued_messages() {
    cancel_contract(create_pool_with_schema(Some("sqlite::memory:")).await.unwrap()).await;
}

async fn cancel_contract(pool: Arc<DbPool>) {
    create(&pool).await;
    assert_eq!(
        admit(
            &pool,
            RequestAdmission {
                turn: Some(&turn("turn_test", false)),
                ..request("initial", &state("owner", 0, "in_progress"), "initial")
            }
        )
        .await
        .unwrap(),
        Admission::Accepted
    );
    // The worker reads an empty queue; cancellation arrives before the terminal commit.
    assert!(pending(pool.as_ref(), "sess_test").await.unwrap().is_empty());
    assert_eq!(
        admit(
            &pool,
            RequestAdmission {
                payload: Some("followup"),
                cancel: true,
                ..request("late", &state("owner", 1, "in_progress"), "late")
            }
        )
        .await
        .unwrap(),
        Admission::Accepted
    );
    assert!(cancel_requested(&pool, "sess_test", "turn_test").await.unwrap());
    assert!(
        finish(
            &pool,
            TurnCompletion {
                owner: "test_owner",
                state: &state("owner", 2, "idle"),
                turn: &turn("turn_test", true),
                require_empty: false,
            }
        )
        .await
        .unwrap()
    );
    assert!(!cancel_requested(&pool, "sess_test", "turn_test").await.unwrap());
    let queued = pending(pool.as_ref(), "sess_test").await.unwrap();
    let late = (
        queued.len(),
        queued[0].payload.as_deref(),
        queued[0].cancel_turn_id.as_deref(),
    );
    assert_eq!(late, (1, Some("followup"), None));
    acknowledge(&pool, "late").await;
    assert_eq!(
        admit(
            &pool,
            RequestAdmission {
                payload: Some("next message"),
                turn: Some(&turn("turn_next", false)),
                ..request("next", &state("owner", 3, "in_progress"), "next")
            }
        )
        .await
        .unwrap(),
        Admission::Accepted
    );
    assert_eq!(
        admit(
            &pool,
            RequestAdmission {
                cancel: true,
                ..request("retry", &state("owner", 4, "in_progress"), "late")
            }
        )
        .await
        .unwrap(),
        Admission::Duplicate
    );
    assert!(!cancel_requested(&pool, "sess_test", "turn_next").await.unwrap());
    assert_eq!(
        pending(pool.as_ref(), "sess_test").await.unwrap()[0].payload.as_deref(),
        Some("next message")
    );
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL pointing to an isolated PostgreSQL database"]
async fn postgres_session_admission_and_completion() {
    let url = std::env::var("TEST_POSTGRES_URL").unwrap();
    let pool = create_pool_with_schema(Some(&url)).await.unwrap();
    agent_session::discard(&pool, "sess_test", "owner").await.unwrap();
    admission_contract(pool.clone()).await;
    agent_session::discard(&pool, "sess_test", "owner").await.unwrap();
    rollback_contract(pool.clone()).await;
    agent_session::discard(&pool, "sess_test", "owner").await.unwrap();
    cancel_contract(pool.clone()).await;
    agent_session::discard(&pool, "sess_test", "owner").await.unwrap();
    ownership_contract(pool.clone()).await;
    agent_session::discard(&pool, "sess_test", "owner").await.unwrap();
}

#[tokio::test]
async fn item_ownership_is_exclusive_on_insert_and_update() {
    ownership_contract(create_pool_with_schema(Some("sqlite::memory:")).await.unwrap()).await;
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
}
