use super::test_support as support;

use agentic_core::types::conversations::ConversationMetadata;
use std::sync::Arc;
use std::time::Duration;

use agentic_core::config::{PostgresConfig, SqliteConfig};
use agentic_core::storage::{
    ConversationStore, DbPool, ResponseCheckpoint, ResponseMetadata, ResponseStore, create_pool_with_configs,
    create_pool_with_schema_and_configs,
};
use agentic_core::types::io::InOutItem;
use agentic_core::types::io::{InputItem, InputMessage, InputMessageContent};
use support::persist_turn;
use tokio::sync::Barrier;
use tokio::time::timeout;

fn input_item(text: &str) -> InOutItem {
    InOutItem::Input(InputItem::Message(InputMessage {
        role: "user".to_owned(),
        content: InputMessageContent::Text(text.to_owned()),
        ..Default::default()
    }))
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL pointing to an isolated PostgreSQL database"]
#[allow(
    clippy::too_many_lines,
    reason = "keeps the complete restart persistence lifecycle in one integration test"
)]
async fn postgres_migrations_and_state_survive_pool_restarts() {
    let database_url = std::env::var("TEST_POSTGRES_URL").expect("TEST_POSTGRES_URL must be set");
    let postgres_config = PostgresConfig {
        max_connections: 2,
        acquire_timeout: Duration::from_secs(5),
        lock_timeout: Duration::from_secs(1),
        migration_timeout: Duration::from_secs(5),
        statement_timeout: Duration::from_secs(5),
        idle_timeout: Some(Duration::from_secs(30)),
        max_lifetime: Some(Duration::from_secs(60)),
    };
    let response_id = format!("resp_postgres_{}", uuid::Uuid::now_v7());
    let continuation_id = format!("resp_postgres_{}", uuid::Uuid::now_v7());
    let conversation_response_id = format!("resp_postgres_{}", uuid::Uuid::now_v7());
    let conversation_continuation_id = format!("resp_postgres_{}", uuid::Uuid::now_v7());
    let metadata = ResponseMetadata::default();

    let first_pool = create_pool_with_schema_and_configs(Some(&database_url), SqliteConfig::default(), postgres_config)
        .await
        .expect("initialize clean PostgreSQL database");
    assert_eq!(first_pool.options().get_max_connections(), 2);
    let statement_timeout: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(first_pool.as_ref())
        .await
        .expect("inspect PostgreSQL statement timeout");
    assert_eq!(statement_timeout, "5s");
    let created_at_type: String = sqlx::query_scalar(
        "SELECT data_type FROM information_schema.columns \
         WHERE table_schema = current_schema() AND table_name = 'conversations' AND column_name = 'created_at'",
    )
    .fetch_one(first_pool.as_ref())
    .await
    .expect("inspect PostgreSQL timestamp column");
    assert_eq!(created_at_type, "bigint");
    let future_conversation_id = format!("conv_postgres_{}", uuid::Uuid::now_v7());
    let future_timestamp = i64::from(i32::MAX) + 1;
    sqlx::query("INSERT INTO conversations (id, created_at) VALUES ($1, $2)")
        .bind(&future_conversation_id)
        .bind(future_timestamp)
        .execute(first_pool.as_ref())
        .await
        .expect("persist timestamp beyond PostgreSQL INT4 range");
    let stored_future_timestamp: i64 = sqlx::query_scalar("SELECT created_at FROM conversations WHERE id = $1")
        .bind(&future_conversation_id)
        .fetch_one(first_pool.as_ref())
        .await
        .expect("load timestamp beyond PostgreSQL INT4 range");
    assert_eq!(stored_future_timestamp, future_timestamp);

    ResponseStore::new(first_pool.clone())
        .persist(&response_id, None, vec![input_item("first turn")], None, &metadata)
        .await
        .expect("persist first response");
    let first_conversation_store = ConversationStore::new(first_pool.clone());
    let conversation = first_conversation_store
        .create("default_tenant", &ConversationMetadata::new(), &[])
        .await
        .expect("create conversation");
    persist_turn(
        &first_conversation_store,
        &conversation.conversation_id,
        &conversation_response_id,
        vec![
            input_item("conversation turn one"),
            input_item("conversation turn one follow-up"),
        ],
        &metadata,
    )
    .await
    .expect("persist first conversation turn");
    first_pool.close().await;

    let second_pool =
        create_pool_with_schema_and_configs(Some(&database_url), SqliteConfig::default(), postgres_config)
            .await
            .expect("repeat migrations after first restart");
    let second_store = ResponseStore::new(second_pool.clone());
    assert_eq!(
        second_store
            .rehydrate(&response_id)
            .await
            .expect("rehydrate first response after restart")
            .1
            .len(),
        1
    );
    second_store
        .persist(
            &continuation_id,
            Some(&second_store.get(&response_id).await.expect("parent").into()),
            vec![input_item("second turn")],
            None,
            &metadata,
        )
        .await
        .expect("persist continuation");
    let second_conversation_store = ConversationStore::new(second_pool.clone());
    assert_eq!(
        second_conversation_store
            .rehydrate(&conversation.conversation_id)
            .await
            .expect("rehydrate conversation after restart")
            .items
            .len(),
        2
    );
    persist_turn(
        &second_conversation_store,
        &conversation.conversation_id,
        &conversation_continuation_id,
        vec![input_item("conversation turn two")],
        &metadata,
    )
    .await
    .expect("persist second conversation turn");
    second_pool.close().await;

    let third_pool = create_pool_with_schema_and_configs(Some(&database_url), SqliteConfig::default(), postgres_config)
        .await
        .expect("repeat migrations after second restart");
    assert_eq!(
        ResponseStore::new(third_pool.clone())
            .rehydrate(&continuation_id)
            .await
            .expect("rehydrate continuation after restart")
            .1
            .len(),
        2
    );
    assert_eq!(
        ConversationStore::new(third_pool)
            .rehydrate(&conversation.conversation_id)
            .await
            .expect("rehydrate full conversation after restart")
            .items
            .len(),
        3
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_POSTGRES_URL pointing to an isolated PostgreSQL database"]
async fn postgres_concurrent_conversation_writes_have_contiguous_sequences() {
    const WRITE_COUNT: usize = 12;

    let database_url = std::env::var("TEST_POSTGRES_URL").expect("TEST_POSTGRES_URL must be set");
    let postgres_config = PostgresConfig {
        max_connections: u32::try_from(WRITE_COUNT).expect("test write count must fit in u32"),
        acquire_timeout: Duration::from_secs(5),
        lock_timeout: Duration::from_secs(1),
        migration_timeout: Duration::from_secs(5),
        statement_timeout: Duration::from_secs(5),
        idle_timeout: Some(Duration::from_secs(30)),
        max_lifetime: Some(Duration::from_secs(60)),
    };
    let first_pool = create_pool_with_schema_and_configs(Some(&database_url), SqliteConfig::default(), postgres_config)
        .await
        .expect("initialize PostgreSQL database");
    let second_pool = create_pool_with_configs(Some(&database_url), SqliteConfig::default(), postgres_config)
        .await
        .expect("create independent PostgreSQL pool");
    let conversation_store = ConversationStore::new(first_pool.clone());
    let conversation = conversation_store
        .create("default_tenant", &ConversationMetadata::new(), &[])
        .await
        .expect("create conversation");
    let barrier = Arc::new(Barrier::new(WRITE_COUNT + 1));
    let mut tasks = Vec::with_capacity(WRITE_COUNT);

    for index in 0..WRITE_COUNT {
        let barrier = Arc::clone(&barrier);
        let pool = if index % 2 == 0 {
            first_pool.clone()
        } else {
            second_pool.clone()
        };
        let conversation_id = conversation.conversation_id.clone();
        // Versioned turns to one conversation conflict by design; concurrent appends exercise the
        // same locked sequence allocation.
        tasks.push(tokio::spawn(async move {
            let store = ConversationStore::new(pool);
            barrier.wait().await;
            store
                .create_items(
                    "default_tenant",
                    &conversation_id,
                    vec![input_item(&format!("concurrent turn {index}"))],
                )
                .await
        }));
    }

    barrier.wait().await;
    for task in tasks {
        task.await
            .expect("join concurrent write")
            .expect("persist concurrent turn");
    }

    let rows = crate::storage::models::conversation::get_with_items(&first_pool, &conversation.conversation_id)
        .await
        .expect("load concurrent conversation items")
        .expect("conversation exists")
        .items;
    let sequences = rows
        .iter()
        .map(|row| row.seq.expect("conversation item sequence"))
        .collect::<Vec<_>>();
    let write_count = i64::try_from(WRITE_COUNT).expect("test write count must fit in i64");
    assert_eq!(sequences, (0..write_count).collect::<Vec<_>>());

    first_pool.close().await;
    second_pool.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_POSTGRES_URL pointing to an isolated PostgreSQL database"]
#[allow(
    clippy::too_many_lines,
    reason = "keeps the complete two-pool race and persistence assertions in one integration test"
)]
async fn postgres_racing_conversation_turns_both_append() {
    let database_url = std::env::var("TEST_POSTGRES_URL").expect("TEST_POSTGRES_URL must be set");
    let postgres_config = PostgresConfig {
        max_connections: 2,
        acquire_timeout: Duration::from_secs(5),
        lock_timeout: Duration::from_secs(1),
        migration_timeout: Duration::from_secs(5),
        statement_timeout: Duration::from_secs(5),
        idle_timeout: Some(Duration::from_secs(30)),
        max_lifetime: Some(Duration::from_secs(60)),
    };
    let first_pool = create_pool_with_schema_and_configs(Some(&database_url), SqliteConfig::default(), postgres_config)
        .await
        .expect("initialize PostgreSQL database");
    let second_pool = create_pool_with_configs(Some(&database_url), SqliteConfig::default(), postgres_config)
        .await
        .expect("create independent PostgreSQL pool");
    let store = ConversationStore::new(first_pool.clone());
    let conversation = store
        .create("default_tenant", &ConversationMetadata::new(), &[])
        .await
        .expect("create conversation");
    let barrier = Arc::new(Barrier::new(2));

    let writer = |pool: &Arc<_>, name: &'static str| {
        let store = ConversationStore::new(Arc::clone(pool));
        let conversation_id = conversation.conversation_id.clone();
        let barrier = Arc::clone(&barrier);
        tokio::spawn(async move {
            let response_id = format!("resp_postgres_{}", uuid::Uuid::now_v7());
            let items = vec![
                input_item(&format!("{name} input")),
                input_item(&format!("{name} follow-up")),
            ];
            barrier.wait().await;
            store
                .persist(
                    &conversation_id,
                    &ResponseCheckpoint::default(),
                    &response_id,
                    items.clone(),
                    None,
                    &ResponseMetadata::default(),
                )
                .await
                .map(|()| (response_id, items))
        })
    };
    let (writer_one, writer_two) = (writer(&first_pool, "writer one"), writer(&second_pool, "writer two"));
    let (one_response_id, one_items) = writer_one
        .await
        .expect("join first write")
        .expect("first turn persists");
    let (two_response_id, two_items) = writer_two
        .await
        .expect("join second write")
        .expect("second turn persists");

    // As on OpenAI, both turns commit; the row lock gives each a contiguous run of sequence numbers.
    let rows = crate::storage::models::conversation::get_with_items(&first_pool, &conversation.conversation_id)
        .await
        .expect("load conversation items")
        .expect("conversation exists")
        .items;
    let sequences = rows
        .iter()
        .map(|row| row.seq.expect("conversation item sequence"))
        .collect::<Vec<_>>();
    assert_eq!(sequences, vec![0, 1, 2, 3]);
    let items = store
        .rehydrate(&conversation.conversation_id)
        .await
        .expect("rehydrate conversation items")
        .items;
    assert!(items == [one_items.clone(), two_items.clone()].concat() || items == [two_items, one_items].concat());
    let responses = ResponseStore::new(first_pool.clone());
    for response_id in [one_response_id, two_response_id] {
        responses.get(&response_id).await.expect("both turns are stored");
    }

    first_pool.close().await;
    second_pool.close().await;
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL pointing to an isolated PostgreSQL database"]
async fn postgres_lock_wait_is_bounded_without_blocking_other_conversations() {
    let database_url = std::env::var("TEST_POSTGRES_URL").expect("TEST_POSTGRES_URL must be set");
    let postgres_config = PostgresConfig {
        max_connections: 3,
        acquire_timeout: Duration::from_secs(5),
        lock_timeout: Duration::from_secs(1),
        migration_timeout: Duration::from_secs(5),
        statement_timeout: Duration::from_secs(5),
        idle_timeout: Some(Duration::from_secs(30)),
        max_lifetime: Some(Duration::from_secs(60)),
    };
    let first_pool = create_pool_with_schema_and_configs(Some(&database_url), SqliteConfig::default(), postgres_config)
        .await
        .expect("initialize PostgreSQL database");
    let second_pool = create_pool_with_configs(Some(&database_url), SqliteConfig::default(), postgres_config)
        .await
        .expect("create independent PostgreSQL pool");
    let first_store = ConversationStore::new(first_pool.clone());
    let locked_conversation = first_store
        .create("default_tenant", &ConversationMetadata::new(), &[])
        .await
        .expect("create locked conversation");
    let unrelated_conversation = first_store
        .create("default_tenant", &ConversationMetadata::new(), &[])
        .await
        .expect("create unrelated conversation");
    let mut holding_transaction = first_pool.begin().await.expect("begin lock-holding transaction");
    crate::storage::models::conversation::lock_in_tx(&mut holding_transaction, &locked_conversation.conversation_id)
        .await
        .expect("hold conversation row lock");

    let blocked_store = ConversationStore::new(second_pool.clone());
    let blocked_conversation_id = locked_conversation.conversation_id.clone();
    let mut blocked_write = tokio::spawn(async move {
        persist_turn(
            &blocked_store,
            &blocked_conversation_id,
            &format!("resp_postgres_{}", uuid::Uuid::now_v7()),
            vec![input_item("blocked turn")],
            &ResponseMetadata::default(),
        )
        .await
    });
    let unrelated_store = ConversationStore::new(second_pool.clone());
    let unrelated_response_id = format!("resp_postgres_{}", uuid::Uuid::now_v7());
    let unrelated_metadata = ResponseMetadata::default();
    let unrelated_write = persist_turn(
        &unrelated_store,
        &unrelated_conversation.conversation_id,
        &unrelated_response_id,
        vec![input_item("unrelated turn")],
        &unrelated_metadata,
    );
    tokio::pin!(unrelated_write);
    tokio::select! {
        result = &mut unrelated_write => {
            result.expect("persist unrelated conversation turn");
        }
        result = &mut blocked_write => {
            let result = result.expect("join blocked write");
            panic!("locked write completed before unrelated conversation write: {result:?}");
        }
    }

    let blocked_result = timeout(Duration::from_secs(2), blocked_write)
        .await
        .expect("locked write should respect PostgreSQL lock_timeout")
        .expect("join blocked write");
    assert!(blocked_result.is_err(), "locked write unexpectedly succeeded");

    holding_transaction
        .rollback()
        .await
        .expect("release conversation row lock");
    first_pool.close().await;
    second_pool.close().await;
}

/// A `queued` background row of `owner` whose lease expires at `lease_expires_at`.
async fn enqueue_background_row(pool: &DbPool, owner: &str, lease_expires_at: i64) -> String {
    enqueue_background_row_retained(pool, owner, lease_expires_at, None).await
}

/// As [`enqueue_background_row`], kept for `retention_ms` once terminal, as a `store: false` response is.
async fn enqueue_background_row_retained(
    pool: &DbPool,
    owner: &str,
    lease_expires_at: i64,
    retention_ms: Option<i64>,
) -> String {
    use agentic_core::storage::models::background::{Claim, claim_in_tx};
    use agentic_core::storage::models::response;

    let id = format!("resp_background_{}", uuid::Uuid::now_v7());
    let mut tx = pool.begin().await.expect("begin");
    response::create_in_tx(&mut tx, &id, None, None, Some("[]"), Some("{}"), Some("{}"))
        .await
        .expect("insert the response");
    claim_in_tx(
        &mut tx,
        &id,
        Claim {
            owner,
            lease_expires_at,
            retention_ms,
        },
    )
    .await
    .expect("claim it");
    tx.commit().await.expect("commit");
    id
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL pointing to an isolated PostgreSQL database"]
async fn postgres_background_rows_change_only_through_their_allowed_writer() {
    use agentic_core::storage::BackgroundStatus::{Cancelled, Failed, InProgress, Queued};
    use agentic_core::storage::models::background::{Writer, active_lease, expired, hold_in_tx, renew, transition};

    let database_url = std::env::var("TEST_POSTGRES_URL").expect("TEST_POSTGRES_URL must be set");
    let pool =
        create_pool_with_schema_and_configs(Some(&database_url), SqliteConfig::default(), PostgresConfig::default())
            .await
            .expect("initialize PostgreSQL database");
    let pool = pool.as_ref();
    let active = [Queued, InProgress];
    let id = enqueue_background_row(pool, "bgo_a", 1_000).await;

    // Only the owner claims and renews its row.
    assert!(
        !transition(pool, &id, &[Queued], Writer::Owner("bgo_b"), InProgress, "{}")
            .await
            .unwrap()
    );
    assert!(
        transition(pool, &id, &[Queued], Writer::Owner("bgo_a"), InProgress, "{}")
            .await
            .unwrap()
    );
    assert!(!renew(pool, &id, "bgo_b", 5_000).await.unwrap());
    assert!(renew(pool, &id, "bgo_a", 2_000).await.unwrap());
    assert_eq!(active_lease(pool, &id).await.unwrap(), Some(2_000));

    // Recovery may fail the row only after its lease expires.
    assert!(!expired(pool, 2_000, 100).await.unwrap().contains(&id));
    assert!(expired(pool, 2_001, 100).await.unwrap().contains(&id));
    let recovery = |now| Writer::Recovery { now };
    assert!(
        !transition(pool, &id, &active, recovery(2_000), Failed, "{}")
            .await
            .unwrap()
    );

    // A client cancels it; a terminal row never moves again, and its owner cannot hold it to finish.
    assert!(
        transition(pool, &id, &active, Writer::Client, Cancelled, "{}")
            .await
            .unwrap()
    );
    for writer in [Writer::Owner("bgo_a"), Writer::Client, recovery(i64::MAX)] {
        assert!(!transition(pool, &id, &active, writer, Failed, "{}").await.unwrap());
    }
    assert!(!renew(pool, &id, "bgo_a", 9_000).await.unwrap());
    assert_eq!(active_lease(pool, &id).await.unwrap(), None);
    let mut tx = pool.begin().await.expect("begin");
    assert!(!hold_in_tx(&mut tx, &id, "bgo_a").await.unwrap());
    tx.rollback().await.expect("rollback");
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL pointing to an isolated PostgreSQL database"]
async fn postgres_background_owner_finishes_its_row_and_recovery_uses_the_index() {
    use agentic_core::storage::BackgroundStatus::{Completed, InProgress, Queued};
    use agentic_core::storage::models::background::{FinishedRow, Writer, finish_in_tx, hold_in_tx, transition};

    let database_url = std::env::var("TEST_POSTGRES_URL").expect("TEST_POSTGRES_URL must be set");
    let pool =
        create_pool_with_schema_and_configs(Some(&database_url), SqliteConfig::default(), PostgresConfig::default())
            .await
            .expect("initialize PostgreSQL database");
    let pool = pool.as_ref();
    let id = enqueue_background_row(pool, "bgo_a", i64::MAX).await;
    assert!(
        transition(pool, &id, &[Queued], Writer::Owner("bgo_a"), InProgress, "{}")
            .await
            .unwrap()
    );
    let mut tx = pool.begin().await.expect("begin");
    assert!(
        !hold_in_tx(&mut tx, &id, "bgo_b").await.unwrap(),
        "only the owner holds its row"
    );
    assert!(hold_in_tx(&mut tx, &id, "bgo_a").await.unwrap());
    let row = FinishedRow {
        id: &id,
        history_item_ids: "[\"item_a\"]",
        snapshot: "{\"status\":\"completed\"}",
        metadata: "{\"model\":\"m\"}",
    };
    finish_in_tx(&mut tx, row, Completed).await.expect("finish");
    tx.commit().await.expect("commit");
    let (status, history, snapshot): (String, String, String) =
        sqlx::query_as("SELECT background_status, history_item_ids, snapshot FROM responses WHERE id = $1")
            .bind(&id)
            .fetch_one(pool)
            .await
            .expect("read the finished row");
    assert_eq!(
        (status.as_str(), history.as_str(), snapshot.as_str()),
        ("completed", "[\"item_a\"]", "{\"status\":\"completed\"}")
    );
    let mut tx = pool.begin().await.expect("begin");
    assert!(
        !hold_in_tx(&mut tx, &id, "bgo_a").await.unwrap(),
        "a finished row is not held again"
    );
    tx.rollback().await.expect("rollback");

    // The recovery scan's predicate matches the partial index.
    let mut connection = pool.acquire().await.expect("acquire");
    sqlx::query("SET enable_seqscan = off")
        .execute(&mut *connection)
        .await
        .expect("prefer index scans");
    let plan: Vec<String> = sqlx::query_scalar(
        "EXPLAIN SELECT id FROM responses \
         WHERE background_status IN ('queued', 'in_progress') AND background_lease_expires_at < 1 \
         ORDER BY background_lease_expires_at, id LIMIT 100",
    )
    .fetch_all(&mut *connection)
    .await
    .expect("explain the recovery scan");
    assert!(
        plan.iter().any(|line| line.contains("idx_responses_background_active")),
        "{plan:#?}"
    );
}

/// Wait until another connection's statement starting with `statement` waits for a lock.
async fn wait_for_lock(pool: &DbPool, statement: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let waiting = "SELECT COUNT(*) FROM pg_stat_activity WHERE datname = current_database() \
                       AND wait_event_type = 'Lock' AND query LIKE $1";
        while sqlx::query_scalar::<_, i64>(waiting)
            .bind(format!("{statement}%"))
            .fetch_one(pool)
            .await
            .expect("read waiting statements")
            == 0
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{statement} never waited for a lock"));
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL pointing to an isolated PostgreSQL database"]
async fn postgres_deleting_a_response_reaches_past_one_deleted_by_retention_meanwhile() {
    use agentic_core::storage::models::response::{create_in_tx, delete_in_tx, delete_past_retention_in_tx, get};

    let database_url = std::env::var("TEST_POSTGRES_URL").expect("TEST_POSTGRES_URL must be set");
    let pool =
        create_pool_with_schema_and_configs(Some(&database_url), SqliteConfig::default(), PostgresConfig::default())
            .await
            .expect("initialize PostgreSQL database");
    let run = uuid::Uuid::now_v7();
    let [first, gone, child] = ["first", "gone", "child"].map(|name| format!("resp_{name}_{run}"));
    let mut tx = pool.begin().await.expect("begin");
    for (id, previous, history) in [
        (&first, None, r#"["first"]"#),
        (&gone, Some(first.as_str()), r#"["first","gone"]"#),
        (&child, Some(gone.as_str()), r#"["first","gone","child"]"#),
    ] {
        create_in_tx(&mut tx, id, None, previous, Some(history), None, None)
            .await
            .expect("insert a response");
    }
    tx.commit().await.expect("commit");
    sqlx::query("UPDATE responses SET background_retained_until = 1 WHERE id = $1")
        .bind(&gone)
        .execute(pool.as_ref())
        .await
        .expect("end its retention");

    // Maintenance has deleted the middle response but not committed, so the client's deletion of the first one
    // still finds it, and waits for it.
    let mut maintenance = pool.begin().await.expect("begin");
    assert!(delete_past_retention_in_tx(&mut maintenance, &gone, 1).await.unwrap());
    let deletion = tokio::spawn({
        let (pool, first) = (std::sync::Arc::clone(&pool), first.clone());
        async move {
            let mut tx = pool.begin().await.expect("begin");
            assert!(delete_in_tx(&mut tx, &first).await.expect("delete the first response"));
            tx.commit().await.expect("commit");
        }
    });
    wait_for_lock(&pool, "UPDATE responses SET history_item_ids").await;
    maintenance.commit().await.expect("commit");
    deletion.await.expect("the client's deletion");

    let child = get(pool.as_ref(), &child).await.unwrap().expect("the child is kept");
    assert_eq!(child.history_item_ids.as_deref(), Some(r#"["gone","child"]"#));
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL pointing to an isolated PostgreSQL database"]
async fn postgres_a_hold_and_a_deletion_by_retention_never_both_succeed() {
    use agentic_core::storage::models::response::{delete_past_retention_in_tx, get_including_past_retention, hold};

    let database_url = std::env::var("TEST_POSTGRES_URL").expect("TEST_POSTGRES_URL must be set");
    let pool =
        create_pool_with_schema_and_configs(Some(&database_url), SqliteConfig::default(), PostgresConfig::default())
            .await
            .expect("initialize PostgreSQL database");
    let [held, deleted] = [
        enqueue_background_row_retained(&pool, "bgo_a", i64::MAX, Some(1)).await,
        enqueue_background_row_retained(&pool, "bgo_a", i64::MAX, Some(1)).await,
    ];
    sqlx::query("UPDATE responses SET background_retained_until = 1 WHERE id = $1 OR id = $2")
        .bind(&held)
        .bind(&deleted)
        .execute(pool.as_ref())
        .await
        .expect("end their retention");

    // A turn's hold is written first: maintenance waits for it, then keeps the response.
    let mut turn = pool.begin().await.expect("begin");
    assert!(hold(&mut *turn, &held, 100).await.expect("hold"));
    let maintenance = tokio::spawn({
        let (pool, held) = (std::sync::Arc::clone(&pool), held.clone());
        async move {
            let mut tx = pool.begin().await.expect("begin");
            let deleted = delete_past_retention_in_tx(&mut tx, &held, 50).await.expect("delete");
            tx.commit().await.expect("commit");
            deleted
        }
    });
    wait_for_lock(&pool, "UPDATE responses SET background_retained_until").await;
    turn.commit().await.expect("commit");
    assert!(!maintenance.await.expect("maintenance"));
    let kept = get_including_past_retention(pool.as_ref(), &held).await.expect("read");
    assert!(kept.is_some());
    // Maintenance takes it once the hold lapses.
    let mut tx = pool.begin().await.expect("begin");
    assert!(delete_past_retention_in_tx(&mut tx, &held, 100).await.expect("delete"));
    tx.commit().await.expect("commit");

    // Maintenance deletes first: the hold waits for it, then finds the response gone.
    let mut maintenance = pool.begin().await.expect("begin");
    assert!(
        delete_past_retention_in_tx(&mut maintenance, &deleted, 50)
            .await
            .expect("delete")
    );
    let turn = tokio::spawn({
        let (pool, deleted) = (std::sync::Arc::clone(&pool), deleted.clone());
        async move { hold(pool.as_ref(), &deleted, 100).await.expect("hold") }
    });
    wait_for_lock(&pool, "UPDATE responses SET background_held_until").await;
    maintenance.commit().await.expect("commit");
    assert!(!turn.await.expect("the turn"));
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL pointing to an isolated PostgreSQL database"]
async fn postgres_store_false_rows_are_kept_from_their_terminal_status_then_deleted() {
    use agentic_core::storage::BackgroundStatus::{Cancelled, Completed, Failed, InProgress, Queued};
    use agentic_core::storage::models::background::{FinishedRow, Writer, finish_in_tx, hold_in_tx, transition};
    use agentic_core::storage::models::response::{delete_past_retention_in_tx, get, past_retention};

    const RETENTION: i64 = 60_000;
    let database_url = std::env::var("TEST_POSTGRES_URL").expect("TEST_POSTGRES_URL must be set");
    let pool =
        create_pool_with_schema_and_configs(Some(&database_url), SqliteConfig::default(), PostgresConfig::default())
            .await
            .expect("initialize PostgreSQL database");
    let pool = pool.as_ref();
    let active = [Queued, InProgress];
    let deadline = async |id: &str| -> Option<i64> {
        sqlx::query_scalar("SELECT background_retained_until FROM responses WHERE id = $1")
            .bind(id.to_owned())
            .fetch_one(pool)
            .await
            .expect("read the deadline")
    };
    let finished = enqueue_background_row_retained(pool, "bgo_a", i64::MAX, Some(RETENTION)).await;
    let cancelled = enqueue_background_row_retained(pool, "bgo_a", i64::MAX, Some(RETENTION)).await;
    let lost = enqueue_background_row_retained(pool, "bgo_a", 1_000, Some(RETENTION)).await;
    let stored = enqueue_background_row(pool, "bgo_a", i64::MAX).await;

    // Running starts no retention; each terminal writer starts it when it writes.
    assert!(
        transition(pool, &finished, &[Queued], Writer::Owner("bgo_a"), InProgress, "{}")
            .await
            .unwrap()
    );
    assert_eq!(deadline(&finished).await, None);
    let before = chrono::Utc::now().timestamp_millis();
    let mut tx = pool.begin().await.expect("begin");
    assert!(hold_in_tx(&mut tx, &finished, "bgo_a").await.unwrap());
    let row = FinishedRow {
        id: &finished,
        history_item_ids: "[]",
        snapshot: "{}",
        metadata: "{}",
    };
    finish_in_tx(&mut tx, row, Completed).await.expect("finish");
    tx.commit().await.expect("commit");
    assert!(
        transition(pool, &cancelled, &active, Writer::Client, Cancelled, "{}")
            .await
            .unwrap()
    );
    let after = chrono::Utc::now().timestamp_millis();
    for id in [&finished, &cancelled] {
        let until = deadline(id).await.expect("a deadline");
        assert!(
            (before + RETENTION..=after + RETENTION).contains(&until),
            "{id}: {until}"
        );
    }
    assert!(
        transition(pool, &lost, &active, Writer::Recovery { now: 5_000 }, Failed, "{}")
            .await
            .unwrap()
    );
    assert_eq!(deadline(&lost).await, Some(5_000 + RETENTION));
    assert!(
        transition(pool, &stored, &active, Writer::Client, Cancelled, "{}")
            .await
            .unwrap()
    );
    assert_eq!(deadline(&stored).await, None, "a stored row is kept");

    // Reads hide a row past its deadline; deletion takes it at its deadline, not before.
    assert!(get(pool, &lost).await.unwrap().is_none());
    assert!(get(pool, &finished).await.unwrap().is_some());
    let at = 5_000 + RETENTION;
    assert!(!past_retention(pool, at - 1, 100).await.unwrap().contains(&lost));
    assert!(past_retention(pool, at, 100).await.unwrap().contains(&lost));
    let mut tx = pool.begin().await.expect("begin");
    assert!(!delete_past_retention_in_tx(&mut tx, &finished, at).await.unwrap());
    assert!(delete_past_retention_in_tx(&mut tx, &lost, at).await.unwrap());
    tx.commit().await.expect("commit");
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM responses WHERE id = $1 OR id = $2")
        .bind(&lost)
        .bind(&stored)
        .fetch_one(pool)
        .await
        .expect("count");
    assert_eq!(remaining, 1, "only the stored row is left");

    // The deletion scan's predicate matches the partial index.
    let mut connection = pool.acquire().await.expect("acquire");
    sqlx::query("SET enable_seqscan = off")
        .execute(&mut *connection)
        .await
        .expect("prefer index scans");
    let plan: Vec<String> = sqlx::query_scalar(
        "EXPLAIN SELECT id FROM responses WHERE background_retained_until <= 1 \
         ORDER BY background_retained_until, id LIMIT 100",
    )
    .fetch_all(&mut *connection)
    .await
    .expect("explain the deletion scan");
    assert!(
        plan.iter()
            .any(|line| line.contains("idx_responses_background_retained_until")),
        "{plan:#?}"
    );
}
