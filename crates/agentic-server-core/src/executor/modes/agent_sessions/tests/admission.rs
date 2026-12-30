use super::*;
use crate::storage::models::agent_session;
use crate::storage::types::agent_session::AgentRecordType;
use crate::types::io::InputItem;

fn messages() -> CreateSessionEvents {
    serde_json::from_value(json!({"events":[{"type":"agent.session.input.message","input":[
        {"role":"user","content":[{"type":"input_text","text":"queued once"}]}]}]}))
    .unwrap()
}

#[tokio::test]
async fn admission_rolls_back_turn_receipts_and_items_on_failure() {
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let handler = AgentSessionHandler::new(AgentStore::new(Arc::clone(&pool)));
    let (session, _) = waiting_session(&handler, None).await;
    let turn = SessionTurn::new(&session);
    assert_eq!(
        handler
            .store
            .admit("other", 0, &session, Some(&turn), "foreign", &messages())
            .await
            .unwrap(),
        Admission::Retry
    );
    assert_eq!(
        handler
            .store
            .admit("owner", 99, &session, Some(&turn), "stale", &messages())
            .await
            .unwrap(),
        Admission::Retry
    );
    let invalid: CreateSessionEvents = serde_json::from_value(json!({"events":[{
        "type":"agent.session.input.tool_result","turn_id":"missing_turn","call_id":"call_a","success":true,"output":"x"
    }]}))
    .unwrap();
    assert!(
        handler
            .store
            .admit("owner", 0, &session, Some(&turn), "rollback", &invalid)
            .await
            .is_err()
    );
    assert!(!handler.store.admitted(&session.id, "rollback").await.unwrap());
    assert!(handler.store.pending(&session.id).await.unwrap().is_empty());
    assert_eq!(handler.store.turns(&session.id).await.unwrap().len(), 1);
    assert_eq!(handler.store.get("owner", &session.id).await.unwrap().unwrap().1, 0);
}

#[tokio::test]
async fn admission_preserves_input_keys_cancellation_and_item_identity() {
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let handler = AgentSessionHandler::new(AgentStore::new(Arc::clone(&pool)));
    let (mut session, turn) = waiting_session(&handler, None).await;
    assert_eq!(
        handler
            .store
            .admit("owner", 0, &session, None, "input_key", &messages())
            .await
            .unwrap(),
        Admission::Accepted
    );
    let channel = handler.runtime.channel(&session.id, 1024 * 1024);
    let result = handler
        .apply_pending("owner", &mut session, &turn, &channel)
        .await
        .unwrap();
    assert!(result.items.is_empty());
    let cancel = CreateSessionEvents {
        events: vec![SessionInputEvent::Cancel],
    };
    assert_eq!(
        handler
            .store
            .admit("owner", 1, &session, None, "cancel_key", &cancel)
            .await
            .unwrap(),
        Admission::Accepted
    );
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'agent_%' ORDER BY name")
            .fetch_all(pool.as_ref())
            .await
            .unwrap();
    assert_eq!(tables, ["agent_session_turns", "agent_sessions"]);
    assert!(handler.store.admitted(&session.id, "input_key").await.unwrap());
    assert!(handler.store.cancel_requested(&session.id, &turn.id).await.unwrap());
    assert_eq!(
        handler
            .store
            .admit("owner", 2, &session, None, "input_key", &messages())
            .await
            .unwrap(),
        Admission::Duplicate
    );
    let mut terminal = session.clone();
    terminal.status = SessionStatus::Idle;
    terminal.required_actions.clear();
    let finished = handler.store.finish("owner", 2, &terminal, &turn, true, false).await;
    assert!(!finished.unwrap());
    assert_eq!(handler.store.get("owner", &session.id).await.unwrap().unwrap().1, 2);
    let held = handler.store.held(&session.id).await.unwrap();
    assert_eq!(held.len(), 1);
    let row_id = held[0].id.clone();
    let public_id = held[0].item.id.clone();
    let (_, history, _) = handler.store.rehydrate(&session.id).await.unwrap();
    assert!(
        !history.iter().any(|item| item.id == public_id),
        "queued input must not reach inference early"
    );
    // Release the held message, applying the existing row rather than creating another copy.
    session.required_actions.clear();
    let result = handler
        .apply_pending("owner", &mut session, &turn, &channel)
        .await
        .unwrap();
    assert!(result.cancel && !result.items.is_empty());
    let rows = handler.store.items(&session.id, true).await.unwrap();
    let applied: Vec<_> = rows.iter().filter(|row| row.item.id == public_id).collect();
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0].id, row_id);
    assert!(matches!(applied[0].item.data, InOutItem::Input(InputItem::Message(_))));
    assert!(handler.store.held(&session.id).await.unwrap().is_empty());
    assert!(handler.store.admitted(&session.id, "input_key").await.unwrap());
    let row = agent_session::get(pool.as_ref(), &session.id, "owner")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.record_type, AgentRecordType::Session);
    handler.store.delete("owner", &session.id).await.unwrap();
    assert!(!handler.store.admitted(&session.id, "input_key").await.unwrap());
    assert!(handler.store.items(&session.id, true).await.unwrap().is_empty());
}
