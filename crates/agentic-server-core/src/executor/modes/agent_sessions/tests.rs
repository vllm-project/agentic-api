mod admission;
mod history_stores;
mod memory_stores;

use super::multi_agent::SessionAgentRun;
use super::*;
use crate::storage::types::agent_session::Admission;
use crate::storage::{DbPool, create_pool_with_schema};
use crate::types::agent::{AgentIdentity, AgentTurnId, AgentTurnKey};
use crate::types::agent_commands::{AgentCommand, WaitAgent};
use crate::types::agent_sessions::events::{CreateSessionEvents, SessionInputEvent};
use crate::types::agent_sessions::{RequiredAction, TurnStatus};
use serde_json::json;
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
        let (mut session, mut turn) = waiting_session(&handler, None).await;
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
                    output: Some("late".into()),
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
        let stale = handler.store.finish("owner", 1, &session, &turn, false, false).await;
        assert!(!stale.unwrap());
        assert_eq!(handler.store.pending(&session.id).await.unwrap().len(), 4);
        let current = handler.store.finish("owner", 2, &session, &turn, false, false).await;
        assert!(current.unwrap());

        let queued = handler.store.pending(&session.id).await.unwrap();
        assert_eq!(queued.len(), 2, "only the two accepted message items remain queued");
        assert!(!handler.store.cancel_requested(&session.id, &turn.id).await.unwrap());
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
        assert!(!applied.items.is_empty());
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
        discard_session(&handler, &session).await;
    }
}

async fn discard_session(handler: &AgentSessionHandler, session: &SessionResource) {
    handler
        .store
        .discard("owner", &session.id, &Enrollment::default())
        .await
        .unwrap();
}

/// `OpenAI` holds a message sent while calls wait for results and adds it after them (requires-action cassette). The
/// held message must keep the waiting turn resumable once its owner releases the session.
#[tokio::test]
async fn held_message_follows_tool_results_and_keeps_the_turn_resumable() {
    let handler = AgentSessionHandler::new(AgentStore::new(
        create_pool_with_schema(Some("sqlite::memory:")).await.unwrap(),
    ));
    let (mut session, turn) = waiting_session(&handler, None).await;
    let channel = handler.runtime.channel(&session.id, 1024 * 1024);
    let message = |text: &str| {
        json!({"type": "agent.session.input.message", "input": [{"role": "user", "content": [
            {"type": "input_text", "text": text}
        ]}]})
    };
    let held: CreateSessionEvents = serde_json::from_value(json!({ "events": [message("first")] })).unwrap();
    let admitted = handler.store.admit("owner", 0, &session, None, "held", &held);
    assert_eq!(admitted.await.unwrap(), Admission::Accepted);
    let applied = handler.apply_pending("owner", &mut session, &turn, &channel);
    assert!(applied.await.unwrap().items.is_empty());
    handler.store.release(&session.id).await.unwrap();
    assert!(!handler.store.recover_session("owner", &session.id).await.unwrap());

    // One request answers every call and sends a later message; the held message still comes first.
    let mut events: Vec<_> = session
        .required_actions
        .iter()
        .map(|RequiredAction::FunctionCall { call_id, .. }| {
            json!({"type": "agent.session.input.tool_result", "call_id": call_id, "turn_id": turn.id, "success": true,
            "output": "done"})
        })
        .collect();
    events.push(message("second"));
    let results: CreateSessionEvents = serde_json::from_value(json!({ "events": events })).unwrap();
    let admitted = handler.store.admit("owner", 1, &session, None, "results", &results);
    assert_eq!(admitted.await.unwrap(), Admission::Resumed);
    let applied = handler.apply_pending("owner", &mut session, &turn, &channel);
    assert!(!applied.await.unwrap().items.is_empty());
    assert!(session.required_actions.is_empty());
    assert!(handler.store.pending(&session.id).await.unwrap().is_empty());
    let items: Vec<_> = handler
        .store
        .items(&session.id, true)
        .await
        .unwrap()
        .iter()
        .map(|record| {
            let item = serde_json::to_value(&record.item).unwrap();
            (item["type"].clone(), item["content"][0]["text"].clone())
        })
        .collect();
    let expected = [
        ("function_call", None),
        ("function_call", None),
        ("function_call_output", None),
        ("function_call_output", None),
        ("message", Some("first")),
        ("message", Some("second")),
    ]
    .map(|(kind, text)| (json!(kind), json!(text)));
    assert_eq!(items, expected);
}

#[tokio::test]
async fn a_failed_root_hides_the_output_of_subagents_it_left_running() {
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let handler = AgentSessionHandler::new(AgentStore::new(Arc::clone(&pool)));
    let (mut session, mut turn) = waiting_session(&handler, None).await;
    let child = SessionTurn {
        id: "turn_child".into(),
        subagent_id: Some("subagent_child".into()),
        status: TurnStatus::InProgress,
        ..turn.clone()
    };
    let root = SessionTurnIdentity {
        tenant_id: "owner".into(),
        session_id: session.id.clone(),
        turn_id: turn.id.clone(),
        agent_id: turn.agent_id.clone(),
    };
    handler
        .store
        .start_subagent("owner", &turn.id, &child, None)
        .await
        .unwrap();
    let message = serde_json::from_value(json!({"role":"user", "content":"Parked"})).unwrap();
    let items = vec![SessionItem::from_message(message, &child.id).unwrap()];
    // The root's checkpoint at a client-tool wait parks its still-running child with that child's output.
    let parked = [SubagentTurnOutput { turn: child, items }];
    let metadata = ResponseMetadata::default();
    handler
        .store
        .persist(&root, &turn, &[], &metadata, &parked)
        .await
        .unwrap();
    let (_, revision) = handler.current("owner", &session.id).await.unwrap();
    session.status = SessionStatus::Failed;
    turn.status = TurnStatus::Failed;
    turn.completed_at = Some(utcnow_str());
    assert!(
        handler
            .store
            .finish("owner", revision, &session, &turn, false, true)
            .await
            .unwrap()
    );
    // The child's parked output is hidden with the failed root's output, and its turn ends with the root.
    let visibility: String = sqlx::query_scalar("SELECT session_visibility FROM items WHERE turn_id = 'turn_child'")
        .fetch_one(pool.as_ref())
        .await
        .unwrap();
    assert_eq!(visibility, "context");
    let status: String = sqlx::query_scalar("SELECT status FROM agent_session_turns WHERE id = 'turn_child'")
        .fetch_one(pool.as_ref())
        .await
        .unwrap();
    assert_eq!(status, "failed");
}

async fn waiting_session(handler: &AgentSessionHandler, history_store: Option<&str>) -> (SessionResource, SessionTurn) {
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
    if let Some(id) = history_store {
        session.agent.tools = serde_json::from_value(json!([{"type":"history", "store_id":id}])).unwrap();
    }
    let mut turn = SessionTurn::new(&session);
    turn.status = TurnStatus::Waiting;
    let calls: Vec<_> = ["call_old", "call_other"]
        .map(|call_id| {
            let output: OutputItem = serde_json::from_value(json!({
                "type": "function_call", "name": "lookup", "call_id": call_id, "arguments": "{}", "status": "in_progress"
            }))
            .unwrap();
            SessionItem::from_output(output, &turn.id).unwrap().unwrap()
        })
        .into();
    session.required_actions = calls.iter().filter_map(SessionItem::required_action).collect();
    handler
        .store
        .create("owner", &session, &turn, &[], &Enrollment::default())
        .await
        .unwrap();
    let channel = handler.runtime.channel(&session.id, 1024 * 1024);
    handler.append_input("owner", &turn, calls, &channel).await.unwrap();
    (session, turn)
}

#[tokio::test]
async fn early_checkpoint_retains_a_child_wait_until_completion() {
    let handler = AgentSessionHandler::new(AgentStore::new(
        create_pool_with_schema(Some("sqlite::memory:")).await.unwrap(),
    ));
    let (session, turn) = waiting_session(&handler, None).await;
    let identity = SessionTurnIdentity {
        tenant_id: "owner".into(),
        session_id: session.id.clone(),
        turn_id: turn.id,
        agent_id: turn.agent_id,
    };
    let mut run = SessionAgentRun::new(identity, handler.clone(), [].into_iter())
        .await
        .unwrap();
    let root = AgentIdentity::root();
    let child = AgentTurnKey {
        agent: root.child("worker").unwrap(),
        turn: AgentTurnId::new(),
    };
    run.created(&root, &child, "worker".into()).await.unwrap();
    let call = run
        .start_call(
            &child.agent,
            &AgentCommand::Wait(WaitAgent { timeout_ms: 30_000 }),
            None,
            "wait_child",
            "test-model",
            None,
        )
        .unwrap();
    run.item(&call, 0, child.clone());
    let mut items = BTreeMap::from([(0, call)]);
    let failures = HashMap::new();
    let checkpoint = run.checkpoint(&mut items, &failures).unwrap();
    assert!(
        checkpoint[0].items.is_empty(),
        "An unfinished wait still belongs to the coordinator"
    );
    let completed = run
        .finish_call("wait_child", false, &mut items)
        .expect("The wait can still complete");
    run.item(&completed, 1, child);
    items.insert(1, completed);
    let checkpoint = run.checkpoint(&mut items, &failures).unwrap();
    assert_eq!(checkpoint[0].items.len(), 1);
    let item = serde_json::to_value(&checkpoint[0].items[0]).unwrap();
    assert_eq!(item["type"], "wait_for_subagents_call");
    assert_eq!(item["status"], "completed");
    assert!(run.checkpoint(&mut items, &failures).unwrap()[0].items.is_empty());
    discard_session(&handler, &session).await;
}
