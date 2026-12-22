use super::*;
use crate::storage::types::agent_session::Admission;
use crate::storage::{DbPool, create_pool_with_schema};
use crate::types::agent_sessions::events::{CreateSessionEvents, SessionInputEvent};
use crate::types::agent_sessions::{RequiredAction, TurnStatus};
use serde_json::{Map, json};
use std::collections::BTreeMap;

#[tokio::test]
async fn terminal_cleanup_retires_late_tool_results_and_processes_queued_messages() {
    terminal_queue_contract(create_pool_with_schema(Some("sqlite::memory:")).await.unwrap()).await;
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL pointing to an isolated PostgreSQL database"]
async fn postgres_terminal_cleanup_retires_late_tool_results_and_processes_queued_messages() {
    let url = std::env::var("TEST_POSTGRES_URL").unwrap();
    terminal_queue_contract(create_pool_with_schema(Some(&url)).await.unwrap()).await;
}

async fn terminal_queue_contract(pool: Arc<DbPool>) {
    for status in [TurnStatus::Cancelled, TurnStatus::Completed] {
        let handler = AgentSessionHandler::new(AgentStore::new(Arc::clone(&pool)));
        let (mut session, mut turn) = waiting_session(&handler).await;
        let channel = handler.runtime.channel(&session.id, 1024 * 1024);

        // Deterministically reproduce admission after the worker's last queue read, while
        // cancellation/completion cleanup is still running and before its terminal commit.
        assert!(handler.store.pending(&session.id).await.unwrap().is_empty());
        let late: CreateSessionEvents = serde_json::from_value(json!({"events": [
            {"type": "agent.session.input.message", "input": [{"role": "user", "content": [
                {"type": "input_text", "text": "first queued message"}
            ]}]},
            {"type": "agent.session.input.tool_result", "call_id": "call_old", "turn_id": turn.id,
             "success": true, "output": "late result"},
            {"type": "agent.session.input.message", "input": [{"role": "user", "content": [
                {"type": "input_text", "text": "second queued message"}
            ]}]}
        ]}))
        .unwrap();
        assert_eq!(
            handler
                .store
                .admit("owner", 0, &session, None, "late", &late)
                .await
                .unwrap(),
            Admission::Accepted
        );
        let tool_only = CreateSessionEvents {
            events: vec![
                SessionInputEvent::ToolResult {
                    call_id: "call_other".into(),
                    turn_id: turn.id.clone(),
                    success: true,
                    output: None,
                    error: None,
                },
                SessionInputEvent::Cancel,
            ],
        };
        assert_eq!(
            handler
                .store
                .admit("owner", 1, &session, None, "tool_only", &tool_only)
                .await
                .unwrap(),
            Admission::Accepted
        );
        session.status = SessionStatus::Idle;
        session.required_actions.clear();
        turn.status = status;
        turn.completed_at = Some(utcnow_str());
        // Admission changed the revision: an older terminal write must roll back completely.
        assert!(!handler.store.finish("owner", 1, &session, &turn, false).await.unwrap());
        assert_eq!(handler.store.pending(&session.id).await.unwrap().len(), 2);
        assert!(handler.store.finish("owner", 2, &session, &turn, false).await.unwrap());

        let queued = handler.store.pending(&session.id).await.unwrap();
        assert_eq!(queued.len(), 1, "a tool-only request must stop occupying the queue");
        assert!(queued[0].cancel_turn_id.is_none());
        session.status = SessionStatus::InProgress;
        let next = SessionTurn::new(&session);
        let empty = CreateSessionEvents { events: Vec::new() };
        assert_eq!(
            handler
                .store
                .admit("owner", 3, &session, Some(&next), "next", &empty)
                .await
                .unwrap(),
            Admission::Accepted
        );
        for (key, input) in [("late", &late), ("tool_only", &tool_only)] {
            assert_eq!(
                handler
                    .store
                    .admit("owner", 4, &session, None, key, input)
                    .await
                    .unwrap(),
                Admission::Duplicate
            );
        }
        let applied = handler
            .apply_pending("owner", &mut session, &next, &channel)
            .await
            .unwrap();
        assert!(applied.received);
        assert!(!applied.cancel);
        assert!(handler.store.pending(&session.id).await.unwrap().is_empty());
        let items = handler.store.items(&session.id, true).await.unwrap();
        let messages: Vec<_> = items
            .iter()
            .filter(|item| item.item.turn_id == next.id)
            .map(|item| {
                serde_json::to_value(&item.item).unwrap()["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(messages, ["first queued message", "second queued message"]);
        handler.store.discard("owner", &session.id).await.unwrap();
    }
}

async fn waiting_session(handler: &AgentSessionHandler) -> (SessionResource, SessionTurn) {
    let request: AgentsRequestPayload = serde_json::from_value(json!({"agent": {"model": "test-model"}})).unwrap();
    let mut session = SessionResource {
        id: uuid7_str("sess_"),
        object: "agent.session".into(),
        created_at: utcnow_str(),
        last_active_at: utcnow_str(),
        expires_after: None,
        status: SessionStatus::RequiresAction,
        required_actions: Vec::new(),
        error: None,
        agent: request.agent.into_option().unwrap().into_configuration().unwrap(),
        environment: SessionEnvironment::None,
        metadata: BTreeMap::new(),
        vault_ids: Vec::new(),
        usage: None,
        spend_control: SpendControl::default(),
        review: ReviewMode::None,
    };
    let mut turn = SessionTurn::new(&session);
    turn.status = TurnStatus::Waiting;
    for call_id in ["call_old", "call_other"] {
        session.required_actions.push(RequiredAction::FunctionCall {
            call_id: call_id.into(),
            turn_id: turn.id.clone(),
            name: "lookup".into(),
            arguments: Map::new(),
        });
    }
    handler.store.create("owner", &session, &turn, &[]).await.unwrap();
    let channel = handler.runtime.channel(&session.id, 1024 * 1024);
    for (id, call_id) in [("fc_old", "call_old"), ("fc_other", "call_other")] {
        let call: SessionItem = serde_json::from_value(json!({
            "id": id, "turn_id": turn.id, "type": "function_call", "name": "lookup",
            "call_id": call_id, "arguments": {}, "status": "completed"
        }))
        .unwrap();
        handler
            .append_input("owner", &turn, vec![call], &channel)
            .await
            .unwrap();
    }
    (session, turn)
}
