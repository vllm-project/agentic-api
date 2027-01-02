use std::collections::HashMap;

use futures::future::join_all;
use tokio::sync::Barrier;

use super::*;
use crate::store::MAX_PENDING_MESSAGES;

async fn three_workers(database: &Database) -> Router {
    let mut configuration = config(1);
    configuration.agents.push(AgentConfiguration {
        id: "c".into(),
        attempt_id: "c1".into(),
        generation: 1,
        token: D.into(),
    });
    router(Service::new(configuration, &database.url()).await.unwrap())
}

async fn push(app: &Router, key: &str, body: &str) -> (StatusCode, Vec<u8>) {
    call(app, "POST", "broadcasts", A, Some(key), body).await
}

#[tokio::test]
async fn broadcast_retry_and_independent_recipient_pull() {
    let database = Database::new();
    let app = three_workers(&database).await;
    let body = r#"{"content":"all peers"}"#;
    let (first, second) = tokio::join!(push(&app, "fanout", body), push(&app, "fanout", body));
    let (created, replay) = if first.0 == StatusCode::CREATED {
        (first, second)
    } else {
        (second, first)
    };
    let recorded: BroadcastReceipt = parse(created, StatusCode::CREATED);
    assert_eq!(parse::<BroadcastReceipt>(replay, StatusCode::OK), recorded);
    assert_eq!(
        push(&app, "fanout", r#"{"content":"changed"}"#).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(recorded.author, "a");
    assert_eq!(
        recorded
            .recipients
            .iter()
            .map(|peer| peer.recipient.as_str())
            .collect::<Vec<_>>(),
        ["b", "c"]
    );

    let detail = format!("broadcasts/{}", recorded.id);
    assert_eq!(call(&app, "GET", &detail, B, None, "").await.0, StatusCode::FORBIDDEN);
    let review = call(&app, "GET", &detail, READER, None, "").await;
    assert!(!String::from_utf8_lossy(&review.1).contains("all peers"));
    assert_eq!(parse::<BroadcastReceipt>(review, StatusCode::OK), recorded);
    let queue_events = get_events(&app, 0).await;
    assert_eq!(queue_events.data.len(), 2);
    assert!(
        queue_events
            .data
            .iter()
            .all(|event| event.broadcast_id.as_ref() == Some(&recorded.id))
    );
    assert_eq!(
        call(&app, "POST", "deliveries/claim", A, None, "").await.0,
        StatusCode::NO_CONTENT
    );

    let first = claim(&app, B).await;
    let second = claim(&app, D).await;
    assert_eq!(first.message.id, recorded.recipients[0].message_id);
    assert_eq!(second.message.id, recorded.recipients[1].message_id);
    assert_eq!(first.message.broadcast_id.as_ref(), Some(&recorded.id));
    assert_eq!(second.message.broadcast_id.as_ref(), Some(&recorded.id));
    assert_eq!(first.message.content, "all peers");
    assert_eq!(second.message.content, "all peers");
    assert_ne!(first.receipt, second.receipt);
    let path = format!("messages/{}/complete", first.message.id);
    let body = serde_json::json!({ "receipt": first.receipt }).to_string();
    assert_eq!(
        call(&app, "POST", &path, D, Some("done"), &body).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&app, "POST", &path, B, Some("done"), &body).await.0,
        StatusCode::OK
    );
    assert_eq!(
        call(&app, "POST", "deliveries/claim", B, None, "").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(claim(&app, D).await.receipt, second.receipt);
    assert_eq!(get_events(&app, queue_events.next_cursor).await.data.len(), 3);
}

#[tokio::test]
async fn admission_is_atomic_and_full_queue_can_complete_with_reply() {
    let database = Database::new();
    let app = three_workers(&database).await;
    let directed = send(&app, StatusCode::CREATED).await;
    let pool = sqlx::SqlitePool::connect(&database.url()).await.unwrap();
    // Seed held deliveries through SQLite so this regression test stays small and fast.
    sqlx::query(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i + 1 FROM n WHERE i < ?)
         INSERT INTO mailbox_messages (id, author, recipient, content)
         SELECT 'seed-' || i, 'a', 'b', '.' FROM n",
    )
    .bind(MAX_PENDING_MESSAGES - 2)
    .execute(&pool)
    .await
    .unwrap();
    let body = r#"{"content":"atomic broadcast"}"#;
    let (status, error) = push(&app, "fanout", body).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(error, b"pending mailbox queue is full");
    assert_eq!(get_events(&app, 0).await.data.len(), 1);
    assert_eq!(
        call(&app, "POST", "deliveries/claim", D, None, "").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "messages",
            A,
            Some("final-slot"),
            r#"{"recipient":"b","content":"fill"}"#
        )
        .await
        .0,
        StatusCode::CREATED
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "messages",
            A,
            Some("another"),
            r#"{"recipient":"b","content":"overflow"}"#
        )
        .await
        .0,
        StatusCode::TOO_MANY_REQUESTS
    );

    let delivery = claim(&app, B).await;
    assert_eq!(delivery.message.id, directed.id);
    let path = format!("messages/{}/complete", directed.id);
    let input = serde_json::json!({ "receipt": delivery.receipt, "reply": "ack at capacity" }).to_string();
    let completed: Completed = parse(
        call(&app, "POST", &path, B, Some("complete"), &input).await,
        StatusCode::OK,
    );
    let reply = claim(&app, A).await;
    assert_eq!(Some(&reply.message.id), completed.reply_message_id.as_ref());
    for (worker, delivery) in [(A, reply), (B, claim(&app, B).await)] {
        let path = format!("messages/{}/complete", delivery.message.id);
        let body = serde_json::json!({ "receipt": delivery.receipt }).to_string();
        assert_eq!(
            call(&app, "POST", &path, worker, Some("free-slot"), &body).await.0,
            StatusCode::OK
        );
    }
    let accepted: BroadcastReceipt = parse(push(&app, "fanout", body).await, StatusCode::CREATED);
    assert_eq!(accepted.recipients.len(), 2);
    assert_eq!(claim(&app, D).await.message.id, accepted.recipients[1].message_id);
}

#[tokio::test]
async fn failure_mid_broadcast_rolls_back_every_recipient_and_review_event() {
    let database = Database::new();
    let app = three_workers(&database).await;
    let pool = sqlx::SqlitePool::connect(&database.url()).await.unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_fanout BEFORE INSERT ON mailbox_messages WHEN NEW.recipient = 'c'
         BEGIN SELECT RAISE(ABORT, 'test rollback'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let body = r#"{"content":"rollback fanout"}"#;
    assert_eq!(push(&app, "fanout", body).await.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(get_events(&app, 0).await.data.is_empty());
    for worker in [B, D] {
        assert_eq!(
            call(&app, "POST", "deliveries/claim", worker, None, "").await.0,
            StatusCode::NO_CONTENT
        );
    }
    sqlx::query("DROP TRIGGER fail_fanout").execute(&pool).await.unwrap();
    let accepted: BroadcastReceipt = parse(push(&app, "fanout", body).await, StatusCode::CREATED);
    assert_eq!(accepted.recipients.len(), 2);
}

#[tokio::test]
async fn direct_then_broadcast_preserves_order_and_correlates_out_of_order_replies() {
    let database = Database::new();
    let app = three_workers(&database).await;
    let direct = send(&app, StatusCode::CREATED).await;
    let broadcast: BroadcastReceipt = parse(
        push(&app, "send-1", r#"{"content":"for everyone"}"#).await,
        StatusCode::CREATED,
    );
    assert_eq!(send(&app, StatusCode::OK).await.id, direct.id);
    let first = claim(&app, B).await;
    assert_eq!(first.message.id, direct.id);
    assert_eq!(claim(&app, B).await.receipt, first.receipt);
    let peer = claim(&app, D).await;
    assert_eq!(peer.message.id, broadcast.recipients[1].message_id);

    // The last recipient finishes first. Duplicate completions must replay the
    // original reply ID, including when recipients use the same key.
    for (token, delivery) in [(D, peer), (B, first)] {
        let path = format!("messages/{}/complete", delivery.message.id);
        let body = serde_json::json!({"receipt": delivery.receipt, "reply": "done"}).to_string();
        let complete = || call(&app, "POST", &path, token, Some("done"), &body);
        let (first, retry) = tokio::join!(complete(), complete());
        let settled: Completed = parse(first, StatusCode::OK);
        let duplicate: Completed = parse(retry, StatusCode::OK);
        assert_eq!(settled.reply_message_id, duplicate.reply_message_id);
        let reply = claim(&app, A).await;
        assert_eq!(Some(&reply.message.id), settled.reply_message_id.as_ref());
        assert_eq!(reply.message.reply_to_message_id, Some(delivery.message.id));
        let path = format!("messages/{}/complete", reply.message.id);
        let body = serde_json::json!({"receipt": reply.receipt}).to_string();
        assert_eq!(call(&app, "POST", &path, A, Some("ack"), &body).await.0, StatusCode::OK);
    }
    assert_eq!(claim(&app, B).await.message.id, broadcast.recipients[0].message_id);
    assert_eq!(
        call(&app, "POST", "deliveries/claim", A, None, "").await.0,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn reviewer_and_worker_permissions_are_disjoint() {
    let database = Database::new();
    let app = three_workers(&database).await;
    let directed = send(&app, StatusCode::CREATED).await;
    let detail = format!("messages/{}", directed.id);
    for token in [A, B, D, C] {
        for route in ["events", &detail] {
            assert_eq!(call(&app, "GET", route, token, None, "").await.0, StatusCode::FORBIDDEN);
        }
    }
    for token in [READER, C] {
        assert_eq!(
            call(&app, "POST", "deliveries/claim", token, None, "").await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(
                &app,
                "POST",
                "broadcasts",
                token,
                Some("bad"),
                r#"{"content":"ignored"}"#
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(get_events(&app, 0).await.data.len(), 1);
    assert_eq!(claim(&app, B).await.message.id, directed.id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_swarm_holds_independent_leases_and_retries_concurrent_replies() {
    let database = Database::new();
    let mut configuration = config(1);
    configuration.agents.truncate(1);
    let tokens: Vec<_> = (0..63).map(|i| format!("{i:032}")).collect();
    for (i, token) in tokens.iter().enumerate() {
        configuration.agents.push(AgentConfiguration {
            id: format!("worker-{i:02}"),
            attempt_id: "first".into(),
            generation: 1,
            token: token.clone(),
        });
    }
    let app = router(Service::new(configuration, &database.url()).await.unwrap());
    let broadcast: BroadcastReceipt = parse(push(&app, "all", r#"{"content":"report"}"#).await, StatusCode::CREATED);
    assert_eq!(broadcast.recipients.len(), tokens.len());

    // Every recipient must have its own outstanding lease before anyone can reply.
    let ready = Barrier::new(tokens.len());
    let workers = tokens
        .iter()
        .zip(&broadcast.recipients)
        .map(|(token, recipient)| async {
            let lease = claim(&app, token).await;
            assert_eq!(lease.message.id, recipient.message_id);
            assert_eq!(lease.message.recipient, recipient.recipient);
            assert_eq!(lease.message.broadcast_id.as_ref(), Some(&broadcast.id));
            ready.wait().await;
            let path = format!("messages/{}/complete", lease.message.id);
            let body = serde_json::json!({"receipt": lease.receipt, "reply": recipient.recipient}).to_string();
            let complete = || call(&app, "POST", &path, token, Some("reply"), &body);
            let (first, retry) = tokio::join!(complete(), complete());
            let first: Completed = parse(first, StatusCode::OK);
            let retry: Completed = parse(retry, StatusCode::OK);
            assert_eq!(first.reply_message_id, retry.reply_message_id);
            (first.reply_message_id.unwrap(), lease.message)
        });
    let mut pending: HashMap<_, _> = join_all(workers).await.into_iter().collect();
    assert_eq!(pending.len(), tokens.len());
    for _ in &tokens {
        let reply = claim(&app, A).await;
        let original = pending.remove(&reply.message.id).unwrap();
        assert_eq!(reply.message.reply_to_message_id, Some(original.id));
        assert_eq!(reply.message.author, original.recipient);
        assert_eq!(reply.message.content, original.recipient);
        let path = format!("messages/{}/complete", reply.message.id);
        let body = serde_json::json!({"receipt": reply.receipt}).to_string();
        assert_eq!(call(&app, "POST", &path, A, Some("ack"), &body).await.0, StatusCode::OK);
    }
    assert!(pending.is_empty());
    assert_eq!(
        call(&app, "POST", "deliveries/claim", A, None, "").await.0,
        StatusCode::NO_CONTENT
    );

    // One queue, claim and completion per message, including each linked reply.
    let mut cursor = 0;
    let mut seen = 0;
    loop {
        let page = get_events(&app, cursor).await;
        if page.data.is_empty() {
            break;
        }
        for event in page.data {
            assert!(event.id > cursor);
            cursor = event.id;
            seen += 1;
        }
        assert_eq!(cursor, page.next_cursor);
    }
    assert_eq!(seen, tokens.len() * 6);
}
