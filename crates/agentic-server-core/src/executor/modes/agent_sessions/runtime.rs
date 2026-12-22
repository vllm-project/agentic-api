//! Bounded live delivery and owned execution tasks for managed sessions.

use futures::FutureExt;
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use http::HeaderMap;

use super::execution::TurnContext;
use super::{AgentSessionHandler, SessionError, SessionResult};
use crate::executor::ExecutionContext;
use crate::types::DEFAULT_TENANT_ID;
use crate::types::agent_sessions::items::{SessionFunctionStatus, SessionItemData};
use crate::types::agent_sessions::{
    RequiredAction, SessionEvent, SessionEventData, SessionItem, SessionResource, SessionStatus, SessionTurn,
    TurnError, TurnStatus,
};
use crate::types::io::input::{FunctionToolResultMessage, ToolCallOutput};
use crate::types::io::{InOutItem, InputItem, OutputItem, ResponseUsage};
use crate::utils::common::{serialized_size_up_to, utcnow_str};

const EVENT_CAPACITY: usize = 16;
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

#[derive(Debug)]
pub(super) struct SessionChannel {
    sender: broadcast::Sender<Arc<SessionEvent>>,
    max_bytes: usize,
    stop: CancellationToken,
}

pub struct SessionSubscription {
    receiver: broadcast::Receiver<Arc<SessionEvent>>,
    // A live subscriber keeps this session's shared channel discoverable between turns.
    channel: Arc<SessionChannel>,
    end_at_idle: bool,
    finished: bool,
}

impl SessionSubscription {
    /// Slow consumers terminate explicitly; callers recover through stored items and turns.
    pub async fn next(&mut self) -> Option<Result<Arc<SessionEvent>, broadcast::error::RecvError>> {
        if self.finished {
            return None;
        }
        let received = tokio::select! {
            () = self.channel.stop.cancelled() => return None,
            received = self.receiver.recv() => received,
        };
        match received {
            Ok(event) => {
                if self.end_at_idle && matches!(event.data, SessionEventData::Idle { .. }) {
                    self.finished = true;
                }
                Some(Ok(event))
            }
            Err(broadcast::error::RecvError::Closed) => None,
            Err(error) => {
                self.finished = true;
                Some(Err(error))
            }
        }
    }
}

impl SessionChannel {
    pub(super) fn subscribe(self: &Arc<Self>, end_at_idle: bool) -> SessionSubscription {
        SessionSubscription {
            receiver: self.sender.subscribe(),
            channel: Arc::clone(self),
            end_at_idle,
            finished: false,
        }
    }

    pub(super) fn emit(&self, data: SessionEventData) -> SessionResult<()> {
        let event = SessionEvent::new(data);
        if serialized_size_up_to(&event, self.max_bytes)?.is_none() {
            return Err(SessionError::Unavailable);
        }
        // No subscriber is a normal state. History persistence does not depend on a connection.
        let _ = self.sender.send(Arc::new(event));
        Ok(())
    }
}

impl SessionRuntime {
    pub(super) fn reserve(&self) -> SessionResult<OwnedSemaphorePermit> {
        Arc::clone(&self.capacity)
            .try_acquire_owned()
            .map_err(|_| SessionError::Unavailable)
    }

    pub(super) fn channel(&self, id: &str, max_bytes: usize) -> Arc<SessionChannel> {
        let mut channels = self.channels.lock().unwrap_or_else(PoisonError::into_inner);
        channels.retain(|_, channel| channel.strong_count() != 0);
        if let Some(channel) = channels.get(id).and_then(Weak::upgrade) {
            return channel;
        }
        let (sender, _) = broadcast::channel(EVENT_CAPACITY);
        let channel = Arc::new(SessionChannel {
            sender,
            max_bytes,
            stop: self.stop.clone(),
        });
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
    pub permit: OwnedSemaphorePermit,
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
            let _permit = permit;
            let mut turn = turn;
            let context = TurnContext {
                tenant: &tenant,
                initial: &session,
                channel: &channel,
                exec,
                headers,
                cancel: &cancel,
            };
            let result = AssertUnwindSafe(handler.run_turn(&context, &mut turn, items))
                .catch_unwind()
                .await
                .unwrap_or(Err(SessionError::Unavailable));
            if let Err(error) = result {
                tracing::warn!(session_id = %session.id, %error, "managed session turn failed");
                let failure = handler
                    .finish_turn(
                        &tenant,
                        &mut turn,
                        &channel,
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
                .remove(&session.id);
            let _ = finished.send(true);
        });
        Ok(())
    }

    pub(super) async fn append_input(
        &self,
        session: &str,
        conversation: &str,
        turn: &str,
        items: Vec<SessionItem>,
        channel: &SessionChannel,
    ) -> SessionResult<()> {
        let mut pending = items.into_iter();
        loop {
            let originals: Vec<_> = pending.by_ref().take(20).collect();
            let errors: Vec<_> = originals
                .iter()
                .map(|item| match &item.data {
                    SessionItemData::FunctionCallOutput {
                        status: SessionFunctionStatus::Failed,
                        error,
                        ..
                    } => Some(error.clone()),
                    _ => None,
                })
                .collect();
            let batch = originals
                .into_iter()
                .map(|item| item.into_input().map(InOutItem::Input))
                .collect::<Result<Vec<_>, _>>()?;
            if batch.is_empty() {
                break;
            }
            for (canonical, failure) in self
                .history
                .create_items(DEFAULT_TENANT_ID, conversation, batch)
                .await?
                .data
                .into_iter()
                .zip(errors)
            {
                let id = canonical.id().ok_or(SessionError::Unavailable)?.to_owned();
                self.store.link_item(session, turn, &id, true).await?;
                if let Some(mut item) = SessionItem::from_canonical(canonical, turn)? {
                    if let Some(error) = failure {
                        self.store.mark_failed(&id, error.as_deref()).await?;
                        item.apply_tool_error(error);
                    }
                    channel.emit(SessionEventData::ItemAdded {
                        session_id: session.into(),
                        turn_id: turn.into(),
                        output_index: None,
                        item,
                    })?;
                }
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
        self.store.write_turn(turn).await?;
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
        let session = self
            .set_status(tenant, &turn.session_id, SessionStatus::Idle, Vec::new(), turn.usage)
            .await?;
        channel.emit(event)?;
        channel.emit(SessionEventData::Idle { session })
    }

    async fn resolve_cancelled_calls(&self, tenant: &str, turn: &SessionTurn) -> SessionResult<()> {
        let session = self.retrieve(tenant, &turn.session_id).await?;
        if !session.required_actions.is_empty() {
            let conversation = self
                .store
                .conversation(tenant, &session.id)
                .await?
                .ok_or(SessionError::Conflict)?;
            for reference in self
                .store
                .items(&session.id, true)
                .await?
                .into_iter()
                .filter(|item| item.turn_id == turn.id)
            {
                let canonical = self
                    .history
                    .retrieve_item(DEFAULT_TENANT_ID, &conversation, &reference.id)
                    .await?;
                if let InOutItem::Output(OutputItem::FunctionCall(call)) = canonical
                    && session.required_actions.iter().any(|action| matches!(action, RequiredAction::FunctionCall { call_id, .. } if call_id.strip_prefix("exec_") == Some(call.call_id.as_str())))
                {
                    // The public call fails without a public output, as recorded from OpenAI.
                    // Resolve it only in shared inference history so Responses continuation can proceed.
                    self.history.create_items(DEFAULT_TENANT_ID, &conversation, vec![InOutItem::Input(InputItem::FunctionCallOutput(FunctionToolResultMessage {
                        id: None,
                        status: None,
                        call_id: call.call_id,
                        output: ToolCallOutput::Text("Function call cancelled by the user.".into()),
                    }))]).await?;
                    self.store.mark_failed(&reference.id, None).await?;
                }
            }
        }
        self.store.publish_turn_items(&turn.id).await?;
        Ok(())
    }

    pub(super) async fn set_status(
        &self,
        tenant: &str,
        id: &str,
        status: SessionStatus,
        actions: Vec<RequiredAction>,
        usage: Option<ResponseUsage>,
    ) -> SessionResult<SessionResource> {
        for _ in 0..8 {
            let (mut session, revision) = self.current(tenant, id).await?;
            session.status = status;
            session.required_actions.clone_from(&actions);
            if status == SessionStatus::Idle {
                session.last_active_at = utcnow_str();
            }
            if let Some(usage) = usage {
                session.usage = Some(session.usage.unwrap_or_default().saturating_add(usage));
            }
            if self.store.update(tenant, revision, &session).await? {
                return Ok(session);
            }
        }
        Err(SessionError::Conflict)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    async fn lagging_subscriber_closes_without_blocking_execution() {
        let runtime = SessionRuntime::default();
        let channel = runtime.channel("sess_test", 1024);
        let mut slow = channel.subscribe(false);
        for _ in 0..=EVENT_CAPACITY {
            channel.emit(delta("text")).unwrap();
        }
        assert!(matches!(
            slow.next().await,
            Some(Err(broadcast::error::RecvError::Lagged(_)))
        ));
        assert!(slow.next().await.is_none());
        let mut current = channel.subscribe(false);
        channel.emit(delta("next")).unwrap();
        assert!(current.next().await.unwrap().is_ok());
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
