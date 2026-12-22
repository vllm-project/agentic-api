//! Bounded live delivery and owned execution tasks for managed sessions.

use futures::FutureExt;
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use http::HeaderMap;

use super::execution::AgentRequestContext;
use super::{AgentSessionHandler, SessionError, SessionResult};
use crate::executor::ExecutionContext;
pub(super) use crate::executor::response_events::session::SessionChannel;
pub use crate::executor::response_events::session::SessionSubscription;
use crate::types::agent_sessions::{
    AgentsRequestPayload, RequiredAction, SessionEventData, SessionItem, SessionResource, SessionStatus, SessionTurn,
    SessionTurnIdentity, TurnError, TurnStatus,
};
use crate::types::io::{InOutItem, OutputItem, ResponseUsage};
use crate::utils::common::utcnow_str;

const MAX_ACTIVE_TURNS: usize = 128;

#[derive(Debug)]
pub(super) struct SessionRuntime {
    channels: Mutex<HashMap<String, Weak<SessionChannel>>>,
    runs: Mutex<HashMap<String, LiveRun>>,
    capacity: Arc<Semaphore>,
    stop: CancellationToken,
    tasks: TaskTracker,
}

#[derive(Debug, Clone)]
struct LiveRun {
    cancel: CancellationToken,
    finished: watch::Receiver<bool>,
}

impl Default for SessionRuntime {
    fn default() -> Self {
        Self {
            channels: Mutex::default(),
            runs: Mutex::default(),
            capacity: Arc::new(Semaphore::new(MAX_ACTIVE_TURNS)),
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

    pub(super) fn begin_shutdown(&self) {
        self.capacity.close();
        self.stop.cancel();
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
        let cancel = self.runtime.stop.child_token();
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
            };
            let execution = async {
                let renew = async {
                    loop {
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        if !handler.store.renew(&context.identity.session_id).await? {
                            return Err(SessionError::Conflict);
                        }
                    }
                };
                tokio::select! {
                    result = handler.run_turn(&context, session, &mut turn, items, permit) => result,
                    result = renew => result,
                }
            };
            let result = AssertUnwindSafe(execution)
                .catch_unwind()
                .await
                .unwrap_or(Err(SessionError::Unavailable));
            if let Err(error) = result {
                tracing::warn!(session_id = %context.identity.session_id, %error, "managed session turn failed");
                let failure = handler
                    .finish_turn(
                        &context.identity.tenant_id,
                        &mut turn,
                        &context.channel,
                        TurnStatus::Failed,
                        Some(TurnError {
                            code: "server_error".into(),
                            message: "Session execution failed.".into(),
                        }),
                    )
                    .await;
                if let Err(error) = failure {
                    tracing::warn!(%error, "cannot persist failed session turn");
                }
            }
            handler
                .runtime
                .runs
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&context.identity.session_id);
            let _ = finished.send(true);
        });
        Ok(())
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
        status: TurnStatus,
        error: Option<TurnError>,
    ) -> SessionResult<()> {
        if status == TurnStatus::Cancelled {
            self.resolve_cancelled_calls(tenant, turn).await?;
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
            session.status = SessionStatus::Idle;
            session.required_actions.clear();
            session.last_active_at = utcnow_str();
            if let Some(usage) = turn.usage {
                session.usage = Some(session.usage.unwrap_or_default().saturating_add(usage));
            }
            if self.store.finish(tenant, revision, &session, turn, false).await? {
                break session;
            }
        };
        channel.emit(event)?;
        Ok(channel.emit(SessionEventData::Idle { session })?)
    }

    async fn resolve_cancelled_calls(&self, tenant: &str, turn: &SessionTurn) -> SessionResult<()> {
        let session = self.retrieve(tenant, &turn.session_id).await?;
        if !session.required_actions.is_empty() {
            for reference in self
                .store
                .items(&session.id, true)
                .await?
                .into_iter()
                .filter(|record| record.item.turn_id == turn.id)
            {
                if let InOutItem::Output(OutputItem::FunctionCall(call)) = reference.item.data
                    && session.required_actions.iter().any(|action| matches!(action, RequiredAction::FunctionCall { call_id, .. } if call_id == &call.call_id))
                {
                    // OpenAI records the failed call without inventing a client tool result.
                    self.store.mark_failed(&reference.id, None).await?;
                }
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
