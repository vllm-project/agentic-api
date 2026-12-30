//! Bounded live delivery and owned execution tasks for managed sessions.

use futures::FutureExt;
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use http::HeaderMap;

use super::execution::AgentRequestContext;
use super::{AgentSessionHandler, SessionError, SessionResult};
use crate::executor::ExecutionContext;
use crate::executor::error::ExecutorError;
pub(super) use crate::executor::response_events::session::SessionChannel;
pub use crate::executor::response_events::session::SessionSubscription;
use crate::types::agent_sessions::{
    AgentsRequestPayload, RequiredAction, SessionEventData, SessionItem, SessionResource, SessionStatus, SessionTurn,
    SessionTurnIdentity, TurnError, TurnStatus,
};
use crate::types::io::ResponseUsage;
use crate::utils::common::utcnow_str;

const MAX_ACTIVE_TURNS: usize = 128;
/// Hidden subagent inference, including automatic compaction; work waits for a slot instead of failing.
const MAX_SUBAGENT_ROUNDS: usize = 256;

#[derive(Debug)]
pub(super) struct SessionRuntime {
    channels: Mutex<HashMap<String, Weak<SessionChannel>>>,
    runs: Mutex<HashMap<String, LiveRun>>,
    capacity: Arc<Semaphore>,
    pub(super) subagent_rounds: Arc<Semaphore>,
    stop: CancellationToken,
    tasks: TaskTracker,
}

#[derive(Debug, Clone)]
struct LiveRun {
    cancel: CancellationToken,
    /// Wakes the turn when this process admits input for it.
    input: Arc<Notify>,
    finished: watch::Receiver<bool>,
}

impl Default for SessionRuntime {
    fn default() -> Self {
        Self {
            channels: Mutex::default(),
            runs: Mutex::default(),
            capacity: Arc::new(Semaphore::new(MAX_ACTIVE_TURNS)),
            subagent_rounds: Arc::new(Semaphore::new(MAX_SUBAGENT_ROUNDS)),
            stop: CancellationToken::new(),
            tasks: TaskTracker::new(),
        }
    }
}

impl SessionRuntime {
    pub(super) fn reserve(&self) -> SessionResult<OwnedSemaphorePermit> {
        Arc::clone(&self.capacity)
            .try_acquire_owned()
            .map_err(|_| SessionError::Unavailable)
    }

    pub(super) async fn acquire(&self) -> SessionResult<OwnedSemaphorePermit> {
        Arc::clone(&self.capacity)
            .acquire_owned()
            .await
            .map_err(|_| SessionError::Unavailable)
    }

    pub(super) fn channel(&self, id: &str, max_bytes: usize) -> Arc<SessionChannel> {
        let mut channels = self.channels.lock().unwrap_or_else(PoisonError::into_inner);
        channels.retain(|_, channel| channel.strong_count() != 0);
        if let Some(channel) = channels.get(id).and_then(Weak::upgrade) {
            return channel;
        }
        let channel = Arc::new(SessionChannel::new(id.into(), max_bytes, self.stop.clone()));
        channels.insert(id.into(), Arc::downgrade(&channel));
        channel
    }

    pub(super) async fn cancel(&self, id: &str) {
        let run = self
            .runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned();
        if let Some(mut run) = run {
            run.cancel.cancel();
            let _ = run.finished.wait_for(|finished| *finished).await;
        }
    }

    pub(super) fn wake(&self, id: &str) {
        if let Some(run) = self.runs.lock().unwrap_or_else(PoisonError::into_inner).get(id) {
            run.input.notify_one();
        }
    }

    /// Stops turns before closing capacity, so a turn waiting for a permit stops instead of failing.
    pub(super) fn begin_shutdown(&self) {
        self.stop.cancel();
        self.capacity.close();
        self.subagent_rounds.close();
        self.tasks.close();
    }

    pub(super) async fn shutdown(&self) {
        self.begin_shutdown();
        self.tasks.wait().await;
    }
}

pub(super) struct TurnTask {
    pub permit: Option<OwnedSemaphorePermit>,
    pub tenant: String,
    pub session: SessionResource,
    pub turn: SessionTurn,
    pub items: Vec<SessionItem>,
    pub channel: Arc<SessionChannel>,
    pub exec: Arc<ExecutionContext>,
    pub headers: HeaderMap,
}

impl AgentSessionHandler {
    pub(super) async fn start_turn(&self, task: TurnTask) -> SessionResult<()> {
        let TurnTask {
            permit,
            tenant,
            session,
            turn,
            items,
            channel,
            exec,
            headers,
        } = task;
        let previous = self
            .runtime
            .runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&session.id)
            .cloned();
        if let Some(mut previous) = previous {
            let _ = previous.finished.wait_for(|done| *done).await;
        }
        let cancel = CancellationToken::new();
        let input = Arc::new(Notify::new());
        let (finished, receiver) = watch::channel(false);
        {
            let mut runs = self.runtime.runs.lock().unwrap_or_else(PoisonError::into_inner);
            if runs.contains_key(&session.id) {
                return Err(SessionError::Conflict);
            }
            runs.insert(
                session.id.clone(),
                LiveRun {
                    cancel: cancel.clone(),
                    input: Arc::clone(&input),
                    finished: receiver,
                },
            );
        }
        let handler = self.clone();
        self.runtime.tasks.spawn(async move {
            let mut turn = turn;
            let context = AgentRequestContext {
                identity: SessionTurnIdentity {
                    tenant_id: tenant,
                    session_id: session.id.clone(),
                    turn_id: turn.id.clone(),
                    agent_id: turn.agent_id.clone(),
                },
                request: AgentsRequestPayload::from(&session),
                channel,
                exec,
                headers,
                cancel,
                input,
            };
            let execution = handler.run_leased(&context, session, &mut turn, items, permit);
            let result = tokio::select! {
                biased;
                () = handler.runtime.stop.cancelled() => None,
                result = AssertUnwindSafe(execution).catch_unwind() => Some(result.unwrap_or(Err(SessionError::Unavailable))),
            };
            let stopped = result.is_none();
            handler.settle(&context, &mut turn, result).await;
            handler
                .runtime
                .runs
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&context.identity.session_id);
            let _ = finished.send(true);
            if !stopped {
                let AgentRequestContext {
                    identity, exec, headers, ..
                } = context;
                if let Err(error) = handler.run_queued(identity.tenant_id, &identity.session_id, exec, headers).await {
                    tracing::warn!(session_id = %identity.session_id, %error, "cannot start a turn for queued messages");
                }
            }
        });
        Ok(())
    }

    /// Records how a turn's task ended. Shutdown is not a client cancel: the turn keeps its state for recovery or
    /// resume by the next owner.
    async fn settle(&self, context: &AgentRequestContext, turn: &mut SessionTurn, result: Option<SessionResult<()>>) {
        match result {
            None => {
                if let Err(error) = self.store.release(&context.identity.session_id).await {
                    tracing::warn!(session_id = %context.identity.session_id, %error, "cannot release session lease");
                }
            }
            Some(Err(error)) => {
                tracing::warn!(session_id = %context.identity.session_id, %error, "managed session turn failed");
                let setup_failed = matches!(&error, SessionError::Executor(source) if matches!(source.as_ref(), ExecutorError::McpListToolsFailed(_)));
                if setup_failed {
                    turn.started_at = None;
                }
                let failure = self
                    .finish_turn(
                        &context.identity.tenant_id,
                        turn,
                        &context.channel,
                        (
                            TurnStatus::Failed,
                            if setup_failed {
                                SessionStatus::Failed
                            } else {
                                SessionStatus::Idle
                            },
                        ),
                        Some(if setup_failed {
                            TurnError {
                                code: "internal_error".into(),
                                message: "An internal error occurred.".into(),
                            }
                        } else {
                            TurnError {
                                code: "server_error".into(),
                                message: "Session execution failed.".into(),
                            }
                        }),
                    )
                    .await;
                if let Err(error) = failure {
                    tracing::warn!(%error, "cannot persist failed session turn");
                }
            }
            Some(Ok(())) => {}
        }
    }

    /// Runs the turn while renewing its execution lease. A lost lease stops the turn.
    async fn run_leased(
        &self,
        context: &AgentRequestContext,
        session: SessionResource,
        turn: &mut SessionTurn,
        items: Vec<SessionItem>,
        permit: Option<OwnedSemaphorePermit>,
    ) -> SessionResult<()> {
        let renew = async {
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                if !self.store.renew(&context.identity.session_id).await? {
                    return Err(SessionError::Conflict);
                }
            }
        };
        tokio::select! {
            result = self.run_turn(context, session, turn, items, permit) => result,
            result = renew => result,
        }
    }

    pub(super) async fn append_input(
        &self,
        tenant: &str,
        turn: &SessionTurn,
        items: Vec<SessionItem>,
        channel: &SessionChannel,
    ) -> SessionResult<()> {
        for batch in items.chunks(20) {
            for item in self.store.create_items(tenant, turn, batch).await? {
                channel.emit(SessionEventData::ItemAdded {
                    session_id: turn.session_id.clone(),
                    turn_id: turn.id.clone(),
                    output_index: None,
                    item,
                })?;
            }
        }
        Ok(())
    }

    pub(super) async fn finish_turn(
        &self,
        tenant: &str,
        turn: &mut SessionTurn,
        channel: &SessionChannel,
        status: (TurnStatus, SessionStatus),
        error: Option<TurnError>,
    ) -> SessionResult<()> {
        let (status, session_status) = status;
        if status != TurnStatus::Completed {
            self.fail_unanswered_calls(turn, channel).await?;
        }
        turn.status = status;
        turn.completed_at = Some(utcnow_str());
        turn.error = error;
        let event = match status {
            TurnStatus::Completed => SessionEventData::TurnCompleted {
                session_id: turn.session_id.clone(),
                turn_id: turn.id.clone(),
                turn: turn.clone(),
                usage: turn.usage,
            },
            TurnStatus::Cancelled => SessionEventData::TurnCancelled {
                session_id: turn.session_id.clone(),
                turn_id: turn.id.clone(),
                turn: turn.clone(),
            },
            _ => SessionEventData::TurnFailed {
                session_id: turn.session_id.clone(),
                turn_id: turn.id.clone(),
                turn: turn.clone(),
            },
        };
        let session = loop {
            let (mut session, revision) = self.current(tenant, &turn.session_id).await?;
            session.status = session_status;
            session.error = (session_status == SessionStatus::Failed)
                .then(|| turn.error.as_ref().map(|error| error.message.clone()))
                .flatten();
            session.required_actions.clear();
            session.last_active_at = utcnow_str();
            if let Some(usage) = turn.usage {
                session.usage = Some(session.usage.unwrap_or_default().saturating_add(usage));
            }
            // A turn that did not complete ends the subagent turns it left running.
            let close_subagents = status != TurnStatus::Completed;
            if self
                .store
                .finish(tenant, revision, &session, turn, false, close_subagents)
                .await?
            {
                break session;
            }
        };
        channel.emit(event)?;
        if session_status == SessionStatus::Idle {
            channel.emit(SessionEventData::Idle { session })?;
        }
        Ok(())
    }

    async fn fail_unanswered_calls(&self, turn: &SessionTurn, channel: &SessionChannel) -> SessionResult<()> {
        let records: Vec<_> = self
            .store
            .items(&turn.session_id, true)
            .await?
            .into_iter()
            .filter(|record| record.item.turn_id == turn.id)
            .collect();
        let answered = SessionItem::answered_calls(records.iter().map(|record| &record.item));
        for record in records {
            if !record.item.failed && record.item.is_unanswered_call(&answered) {
                // OpenAI records the failed call without inventing a client tool result,
                // and finishes the streamed call before the terminal turn event.
                self.store.mark_failed(&record.id, None).await?;
                let mut item = record.item;
                item.failed = true;
                channel.emit(SessionEventData::ItemDone {
                    session_id: turn.session_id.clone(),
                    turn_id: turn.id.clone(),
                    output_index: record.output_index,
                    item,
                })?;
            }
        }
        Ok(())
    }

    pub(super) async fn set_status(
        &self,
        tenant: &str,
        turn: &SessionTurn,
        status: SessionStatus,
        actions: Vec<RequiredAction>,
        usage: Option<ResponseUsage>,
    ) -> SessionResult<SessionResource> {
        for _ in 0..8 {
            let (mut session, revision) = self.current(tenant, &turn.session_id).await?;
            session.status = status;
            session.required_actions.clone_from(&actions);
            if status == SessionStatus::Idle {
                session.last_active_at = utcnow_str();
            }
            if let Some(usage) = usage {
                session.usage = Some(session.usage.unwrap_or_default().saturating_add(usage));
            }
            if self.store.update_execution(tenant, revision, &session, turn).await? {
                return Ok(session);
            }
        }
        Err(SessionError::Conflict)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::response_events::session::EVENT_CAPACITY;
    use crate::test_support::TestContext;
    use crate::types::agent_sessions::events::{CreateSessionEvents, SessionInputEvent};
    use crate::types::io::{InOutItem, OutputItem};
    use axum::response::IntoResponse;
    use axum::{Json, Router, routing::post};
    use serde_json::{Value, json};
    use std::fmt::Write;
    use std::future::ready;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::task::JoinHandle;

    /// One completed model response whose only output is `item`.
    fn single_item_response(item: &Value) -> ([(&'static str, &'static str); 1], String) {
        let events = [
            json!({"type":"response.created", "response":{"id":"resp_test", "status":"in_progress"}}),
            json!({"type":"response.output_item.added", "output_index":0, "item":item}),
            json!({"type":"response.output_item.done", "output_index":0, "item":item}),
            json!({"type":"response.completed", "response":{"id":"resp_test", "status":"completed", "output":[item]}}),
        ];
        let body = events.iter().fold(String::new(), |mut body, event| {
            writeln!(body, "data: {event}\n").unwrap();
            body
        });
        ([("content-type", "text/event-stream")], body)
    }

    async fn serve_model(app: Router) -> (String, JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}"), server)
    }

    async fn weather_model(requests: Arc<AtomicUsize>) -> (String, JoinHandle<()>) {
        serve_model(Router::new().route(
            "/v1/responses",
            post(move || {
                requests.fetch_add(1, Ordering::SeqCst);
                async {
                    single_item_response(&json!({"type":"function_call", "id":"fc_weather",
                        "call_id":"call_weather", "name":"get_weather", "arguments":"{}", "status":"completed"}))
                }
            }),
        ))
        .await
    }

    #[tokio::test]
    async fn hidden_subagent_rounds_wait_for_a_shared_inference_slot() {
        assert_subagent_round_capacity(false, false).await;
    }

    #[tokio::test]
    async fn cancelling_a_subagent_waiting_for_capacity_does_not_start_inference() {
        assert_subagent_round_capacity(true, false).await;
    }

    #[tokio::test]
    async fn hidden_subagent_compaction_waits_for_a_shared_inference_slot() {
        assert_subagent_round_capacity(false, true).await;
    }

    #[tokio::test]
    async fn cancelling_subagent_compaction_waiting_for_capacity_does_not_start_inference() {
        assert_subagent_round_capacity(true, true).await;
    }

    async fn subagent_capacity_model(
        compact: bool,
        counted: Arc<AtomicUsize>,
        counted_summaries: Arc<AtomicUsize>,
    ) -> (String, JoinHandle<()>) {
        serve_model(Router::new().route(
            "/v1/responses",
            post(move |Json(request): Json<Value>| {
                let input = request["input"].to_string();
                if request["stream"] == false {
                    // The root's long spawn arguments can also compact. Only the child's summary takes a child slot.
                    let child = !input.contains("call_spawn");
                    if child {
                        counted_summaries.fetch_add(1, Ordering::SeqCst);
                    }
                    let text = if child { "CHILD_COMPACTED" } else { "ROOT_COMPACTED call_spawn" };
                    let response = Json(json!({
                        "id":"resp_summary", "object":"response", "created_at":0,
                        "model":"test-model", "status":"completed",
                        "output":[{"type":"message", "id":"msg_summary", "role":"assistant", "status":"completed",
                            "content":[{"type":"output_text", "text":text, "annotations":[]}]}],
                        "usage":{"input_tokens":100,"output_tokens":5,"total_tokens":105}
                    }))
                    .into_response();
                    return ready(response);
                }
                if input.contains("You are a subagent") {
                    counted.fetch_add(1, Ordering::SeqCst);
                    if compact {
                        assert!(input.contains("CHILD_COMPACTED"), "the child resumes from its summary");
                    }
                }
                let item = if input.contains("You are a subagent") || input.contains("call_spawn") {
                    json!({"type":"message", "id":"msg_test", "role":"assistant", "status":"completed",
                        "content":[{"type":"output_text", "text":"Done", "annotations":[]}]})
                } else {
                    json!({"type":"function_call", "id":"fc_spawn", "call_id":"call_spawn", "name":"spawn_agent",
                        "arguments":json!({"task_name":"worker", "message":if compact { "x".repeat(500_000) } else { "Reply".into() }, "fork_turns":"none"}).to_string(),
                        "status":"completed"})
                };
                ready(single_item_response(&item).into_response())
            }),
        ))
        .await
    }

    async fn assert_subagent_round_capacity(cancel: bool, compact: bool) {
        let children = Arc::new(AtomicUsize::new(0));
        let summaries = Arc::new(AtomicUsize::new(0));
        let (url, server) = subagent_capacity_model(compact, Arc::clone(&children), Arc::clone(&summaries)).await;
        let mut exec = TestContext::new(url).build().await;
        exec.agent_sessions.runtime = Arc::new(SessionRuntime {
            subagent_rounds: Arc::new(Semaphore::new(1)),
            ..SessionRuntime::default()
        });
        let exec = Arc::new(exec);
        let handler = &exec.agent_sessions;
        // Another session's subagent holds the only slot.
        let occupied = Arc::clone(&handler.runtime.subagent_rounds)
            .try_acquire_owned()
            .unwrap();
        let request = serde_json::from_value(json!({
            "agent":{"model":"test-model", "multi_agent":{"enabled":true}},
            "environment":{"type":"none"}, "input":"Delegate", "stream":true
        }))
        .unwrap();
        let (session, subscription) = handler
            .create("owner".into(), request, Arc::clone(&exec), HeaderMap::new())
            .await
            .unwrap();
        let mut subscription = subscription.unwrap();
        let until = |mut subscription: SessionSubscription, done: fn(&SessionEventData) -> bool| async move {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !done(&subscription.next().await.unwrap().data) {}
            })
            .await
            .unwrap();
            subscription
        };
        subscription = until(subscription, |data| {
            matches!(data, SessionEventData::SubagentCreated { .. })
        })
        .await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(children.load(Ordering::SeqCst), 0, "the subagent waits for a slot");
        assert_eq!(
            summaries.load(Ordering::SeqCst),
            0,
            "child compaction waits for the same slot"
        );
        if cancel {
            handler
                .submit(
                    "owner".into(),
                    &session.id,
                    CreateSessionEvents {
                        events: vec![SessionInputEvent::Cancel],
                    },
                    Arc::clone(&exec),
                    HeaderMap::new(),
                    None,
                )
                .await
                .unwrap();
            subscription = until(subscription, |data| {
                matches!(data, SessionEventData::TurnCancelled { .. })
            })
            .await;
        }
        drop(occupied);
        until(subscription, |data| matches!(data, SessionEventData::Idle { .. })).await;
        assert_eq!(children.load(Ordering::SeqCst), usize::from(!cancel));
        assert_eq!(summaries.load(Ordering::SeqCst), usize::from(compact && !cancel));
        assert_eq!(handler.runtime.subagent_rounds.available_permits(), 1);
        assert_eq!(
            handler.store.turns(&session.id).await.unwrap()[0].status,
            if cancel {
                TurnStatus::Cancelled
            } else {
                TurnStatus::Completed
            }
        );
        handler.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn cancelling_a_client_tool_wait_finishes_the_streamed_call() {
        let (url, server) = weather_model(Arc::default()).await;
        let exec = Arc::new(TestContext::new(url).build().await);
        let handler = &exec.agent_sessions;
        let request = serde_json::from_value(json!({
            "agent":{"model":"test-model", "tools":[
                {"type":"function", "name":"get_weather", "description":"Get the weather",
                    "parameters":{"type":"object", "properties":{}}}
            ]},
            "environment":{"type":"none"}, "input":"Get the weather", "stream":true
        }))
        .unwrap();
        let (session, subscription) = handler
            .create("owner".into(), request, Arc::clone(&exec), HeaderMap::new())
            .await
            .unwrap();
        let mut subscription = subscription.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(
                subscription.next().await.unwrap().data,
                SessionEventData::RequiresAction { .. }
            ) {}
        })
        .await
        .unwrap();
        let cancel = CreateSessionEvents {
            events: vec![SessionInputEvent::Cancel],
        };
        handler
            .submit(
                "owner".into(),
                &session.id,
                cancel,
                Arc::clone(&exec),
                HeaderMap::new(),
                None,
            )
            .await
            .unwrap();
        let finished = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match &subscription.next().await.unwrap().data {
                    SessionEventData::ItemDone { item, .. } => break Some(item.clone()),
                    SessionEventData::TurnCancelled { .. } => break None,
                    _ => {}
                }
            }
        })
        .await
        .unwrap()
        .expect("OpenAI finishes the cancelled call before the terminal turn event");
        assert!(finished.failed);
        assert!(matches!(finished.data, InOutItem::Output(OutputItem::FunctionCall(_))));
        handler.shutdown().await;
        server.abort();
    }

    #[tokio::test]
    async fn cancelling_a_resumed_multi_agent_turn_does_not_wait_for_inference_capacity() {
        let requests = Arc::new(AtomicUsize::new(0));
        let (url, server) = weather_model(Arc::clone(&requests)).await;
        let mut exec = TestContext::new(url).build().await;
        exec.agent_sessions.runtime = Arc::new(SessionRuntime {
            capacity: Arc::new(Semaphore::new(1)),
            ..SessionRuntime::default()
        });
        let exec = Arc::new(exec);
        let handler = &exec.agent_sessions;
        let request = serde_json::from_value(json!({
            "agent":{"model":"test-model", "multi_agent":{"enabled":true}, "tools":[
                {"type":"function", "name":"get_weather", "description":"Get the weather",
                    "parameters":{"type":"object", "properties":{}}}
            ]},
            "environment":{"type":"none"}, "input":"Get the weather", "stream":true
        }))
        .unwrap();
        let (session, subscription) = handler
            .create("owner".into(), request, Arc::clone(&exec), HeaderMap::new())
            .await
            .unwrap();
        let mut subscription = subscription.unwrap();
        let waiting = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = subscription.next().await.unwrap();
                if let SessionEventData::RequiresAction { session } = &event.data {
                    break session.clone();
                }
            }
        })
        .await
        .unwrap();
        // Another session occupies the only inference slot while the client answers its tool call.
        let occupied = handler.runtime.reserve().unwrap();
        let RequiredAction::FunctionCall { call_id, turn_id, .. } = &waiting.required_actions[0];
        handler
            .submit(
                "owner".into(),
                &session.id,
                CreateSessionEvents {
                    events: vec![SessionInputEvent::ToolResult {
                        call_id: call_id.clone(),
                        turn_id: turn_id.clone(),
                        success: true,
                        output: Some("Sunny".into()),
                        error: None,
                    }],
                },
                Arc::clone(&exec),
                HeaderMap::new(),
                None,
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(
                subscription.next().await.unwrap().data,
                SessionEventData::InProgress { .. }
            ) {}
        })
        .await
        .unwrap();
        handler
            .submit(
                "owner".into(),
                &session.id,
                CreateSessionEvents {
                    events: vec![SessionInputEvent::Cancel],
                },
                Arc::clone(&exec),
                HeaderMap::new(),
                None,
            )
            .await
            .unwrap();
        let cancelled = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let event = subscription.next().await.unwrap();
                if let SessionEventData::TurnCancelled { turn, .. } = &event.data {
                    break turn.clone();
                }
            }
        })
        .await
        .expect("cancellation must settle before the occupied slot is released");
        assert_eq!(cancelled.id, *turn_id);
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "the resumed round never reaches inference"
        );
        assert_eq!(
            handler.store.turns(&session.id).await.unwrap()[0].status,
            TurnStatus::Cancelled
        );
        drop(occupied);
        handler.shutdown().await;
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        server.abort();
    }

    fn delta(text: &str) -> SessionEventData {
        SessionEventData::TextDelta {
            session_id: "sess_test".into(),
            turn_id: "turn_test".into(),
            item_id: "msg_test".into(),
            output_index: 0,
            content_index: 0,
            delta: text.into(),
        }
    }

    #[tokio::test]
    async fn subscriber_retains_a_burst_in_order() {
        let runtime = SessionRuntime::default();
        let channel = runtime.channel("sess_test", 1024);
        let mut subscriber = channel.subscribe(false);
        for index in 0..120 {
            channel.emit(delta(&index.to_string())).unwrap();
        }
        for index in 0..120 {
            let event = subscriber.next().await.unwrap();
            assert!(matches!(&event.data, SessionEventData::TextDelta { delta, .. } if delta == &index.to_string()));
        }
    }

    #[tokio::test]
    async fn lagging_subscriber_closes_without_blocking_execution() {
        let runtime = SessionRuntime::default();
        let channel = runtime.channel("sess_test", 1024);
        let mut slow = channel.subscribe(false);
        for _ in 0..=EVENT_CAPACITY {
            channel.emit(delta("text")).unwrap();
        }
        let event = slow.next().await.unwrap();
        assert!(matches!(&event.data, SessionEventData::Error { session_id, .. } if session_id == "sess_test"));
        assert_eq!(event.data.event_type(), "error");
        let wire = serde_json::to_value(event.as_ref()).unwrap();
        assert_eq!(wire["type"], "error");
        assert_eq!(wire["session_id"], "sess_test");
        assert!(wire["event_id"].as_str().unwrap().starts_with("evt_"));
        assert!(wire["error"]["code"].is_null());
        assert!(wire["error"]["param"].is_null());
        assert!(slow.next().await.is_none());
        let mut current = channel.subscribe(false);
        channel.emit(delta("next")).unwrap();
        assert!(matches!(
            current.next().await.unwrap().data,
            SessionEventData::TextDelta { .. }
        ));
        runtime.shutdown().await;
        assert!(current.next().await.is_none());
    }

    #[test]
    fn oversized_events_are_rejected_before_broadcast() {
        let runtime = SessionRuntime::default();
        let channel = runtime.channel("sess_test", 256);
        assert!(channel.emit(delta(&"x".repeat(512))).is_err());
    }
}
