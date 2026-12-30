//! Session turn scheduling over the shared prepared inference and tool pipeline.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Notify, OwnedSemaphorePermit};
use tokio_util::sync::CancellationToken;

use super::runtime::SessionChannel;
use http::HeaderMap;

use super::{AgentSessionHandler, SessionError, SessionResult};
use crate::executor::ExecuteRequest;
use crate::executor::ExecutionContext;
use crate::executor::engine::MAX_GATEWAY_TOOL_ROUNDS;
use crate::executor::relay::{RelayLimits, StreamRelay};
use crate::types::agent_sessions::history::HistoryAccess;
use crate::types::agent_sessions::memory::MemoryAccess;
use crate::types::agent_sessions::{
    AgentsRequestPayload, SessionEventData, SessionItem, SessionResource, SessionStatus, SessionTurn,
    SessionTurnIdentity, TurnStatus,
};
use crate::types::request_response::{RequestPayload, ResponsePayload};
use crate::utils::common::utcnow_str;

/// Input admitted by this process wakes the turn at once. Input admitted by another process is observed by polling,
/// which backs off to the maximum interval while the turn waits.
const INPUT_POLL_INTERVAL: Duration = Duration::from_millis(200);
const MAX_INPUT_POLL_INTERVAL: Duration = Duration::from_secs(5);

pub(super) struct AgentRequestContext {
    pub identity: SessionTurnIdentity,
    pub request: AgentsRequestPayload,
    pub channel: Arc<SessionChannel>,
    pub exec: Arc<ExecutionContext>,
    pub headers: HeaderMap,
    pub cancel: CancellationToken,
    pub input: Arc<Notify>,
}

impl AgentSessionHandler {
    pub(super) async fn run_turn(
        &self,
        context: &AgentRequestContext,
        mut session: SessionResource,
        turn: &mut SessionTurn,
        items: Vec<SessionItem>,
        permit: Option<OwnedSemaphorePermit>,
    ) -> SessionResult<()> {
        let AgentRequestContext { identity, channel, .. } = context;
        let tenant = &identity.tenant_id;
        let id = &identity.session_id;
        if turn.status == TurnStatus::Waiting {
            if self.wait_for_input(context, &mut session, turn).await? {
                return Ok(());
            }
        } else {
            channel.emit(SessionEventData::TurnCreated {
                session_id: id.clone(),
                turn_id: turn.id.clone(),
                turn: turn.clone(),
            })?;
            self.append_input(tenant, turn, items, channel).await?;
            let pending = self.apply_pending(tenant, &mut session, turn, channel).await?;
            if pending.cancel {
                return self
                    .finish_turn(
                        tenant,
                        turn,
                        channel,
                        (TurnStatus::Cancelled, SessionStatus::Idle),
                        None,
                    )
                    .await;
            }
            turn.status = TurnStatus::InProgress;
            turn.started_at = Some(utcnow_str());
            self.store.write_turn(turn).await?;
            channel.emit(SessionEventData::InProgress {
                session: session.clone(),
            })?;
            channel.emit(SessionEventData::TurnInProgress {
                session_id: id.clone(),
                turn_id: turn.id.clone(),
                turn: turn.clone(),
            })?;
        }
        let mut permit = permit;
        let mut repair_rounds = 0;
        loop {
            let response = self.execute_round(&session, turn, context, permit.take()).await?;
            let Some(response) = response else {
                self.apply_pending(tenant, &mut session, turn, channel).await?;
                return self
                    .finish_turn(
                        tenant,
                        turn,
                        channel,
                        (TurnStatus::Cancelled, SessionStatus::Idle),
                        None,
                    )
                    .await;
            };
            if let Some(usage) = response.usage {
                turn.usage = Some(turn.usage.unwrap_or_default().saturating_add(usage));
            }
            // The shared coordinator may have admitted client results while children were running.
            session = self.current(tenant, id).await?.0;
            // Scheduling uses published history: hosted function calls already have answers and need no client action.
            let items = self.store.items(id, true).await?;
            let answered = SessionItem::answered_calls(items.iter().map(|record| &record.item));
            let previous_actions = session.required_actions.len();
            let mut failed_calls = false;
            for output in response.output {
                if let Some(item) = SessionItem::from_output(output, &turn.id)? {
                    if !item.is_unanswered_call(&answered) {
                        continue;
                    }
                    match item.required_action() {
                        Some(action) => session.required_actions.push(action),
                        None => failed_calls |= item.failed,
                    }
                }
            }
            // A failed call's error is in history. The model gets the gateway tool round budget to repair it.
            if failed_calls && session.required_actions.is_empty() && repair_rounds < MAX_GATEWAY_TOOL_ROUNDS.get() {
                repair_rounds += 1;
                continue;
            }
            if !session.required_actions.is_empty() {
                turn.status = TurnStatus::Waiting;
                self.store.write_turn(turn).await?;
                // The loop only appends new actions, so equal lengths mean the early published set is unchanged.
                if session.status != SessionStatus::RequiresAction || previous_actions != session.required_actions.len()
                {
                    let current = self
                        .set_status(
                            tenant,
                            turn,
                            SessionStatus::RequiresAction,
                            session.required_actions.clone(),
                            None,
                        )
                        .await?;
                    channel.emit(SessionEventData::RequiresAction { session: current })?;
                }
            }
            if self.wait_for_input(context, &mut session, turn).await? {
                return Ok(());
            }
        }
    }

    /// Returns true when the turn has reached a terminal state.
    async fn wait_for_input(
        &self,
        context: &AgentRequestContext,
        session: &mut SessionResource,
        turn: &mut SessionTurn,
    ) -> SessionResult<bool> {
        let AgentRequestContext {
            identity,
            channel,
            cancel,
            input,
            ..
        } = context;
        let tenant = &identity.tenant_id;
        let mut interval = INPUT_POLL_INTERVAL;
        loop {
            let pending = self.apply_pending(tenant, session, turn, channel).await?;
            if pending.cancel || cancel.is_cancelled() {
                self.finish_turn(
                    tenant,
                    turn,
                    channel,
                    (TurnStatus::Cancelled, SessionStatus::Idle),
                    None,
                )
                .await?;
                return Ok(true);
            }
            if session.required_actions.is_empty() {
                if !pending.items.is_empty() {
                    if turn.status == TurnStatus::Waiting {
                        turn.status = TurnStatus::InProgress;
                        self.store.write_turn(turn).await?;
                        let current = self
                            .set_status(tenant, turn, SessionStatus::InProgress, Vec::new(), None)
                            .await?;
                        channel.emit(SessionEventData::InProgress { session: current })?;
                    }
                    return Ok(false);
                }
                if self.complete_if_empty(tenant, turn, channel).await? {
                    return Ok(true);
                }
            }
            tokio::select! {
                () = cancel.cancelled() => {}
                () = input.notified() => {}
                () = tokio::time::sleep(interval) => interval = (interval * 2).min(MAX_INPUT_POLL_INTERVAL),
            }
        }
    }

    async fn execute_round(
        &self,
        session: &SessionResource,
        turn: &SessionTurn,
        context: &AgentRequestContext,
        permit: Option<OwnedSemaphorePermit>,
    ) -> SessionResult<Option<ResponsePayload>> {
        let cancel = &context.cancel;
        let execution_cancel = CancellationToken::new();
        let offset = self
            .store
            .items(&session.id, true)
            .await?
            .into_iter()
            .filter(|record| record.item.turn_id == turn.id)
            .filter_map(|item| item.output_index)
            .max()
            .map_or(0, |index| index as usize + 1);
        let cancellation = async {
            let mut interval = INPUT_POLL_INTERVAL;
            loop {
                if self.store.cancel_requested(&session.id, &turn.id).await? {
                    return SessionResult::Ok(());
                }
                tokio::select! {
                    () = cancel.cancelled() => return Ok(()),
                    () = context.input.notified() => {}
                    () = tokio::time::sleep(interval) => interval = (interval * 2).min(MAX_INPUT_POLL_INTERVAL),
                }
            }
        };
        tokio::pin!(cancellation);
        // Waiting for client tools releases the slot. Cancel a resumed round's permit wait before starting work.
        let _permit = if let Some(permit) = permit {
            permit
        } else {
            tokio::select! {
                biased;
                result = &mut cancellation => {
                    result?;
                    return Ok(None);
                },
                permit = self.runtime.acquire() => permit?,
            }
        };
        let execution = context.execute(self, offset, execution_cancel.clone());
        tokio::pin!(execution);
        let result = tokio::select! {
            result = &mut cancellation => {
                result?;
                execution_cancel.cancel();
                if session.agent.multi_agent.enabled {
                    // The tree owner joins its children and persists completed public items before cancellation settles.
                    execution.await?;
                }
                return Ok(None);
            },
            result = &mut execution => result?,
        };
        if result.status == "completed" {
            Ok(Some(result))
        } else {
            Err(SessionError::Unavailable)
        }
    }

    async fn complete_if_empty(
        &self,
        tenant: &str,
        turn: &mut SessionTurn,
        channel: &SessionChannel,
    ) -> SessionResult<bool> {
        let (mut session, revision) = self.current(tenant, &turn.session_id).await?;
        session.status = SessionStatus::Idle;
        session.required_actions.clear();
        session.last_active_at = utcnow_str();
        if let Some(usage) = turn.usage {
            session.usage = Some(session.usage.unwrap_or_default().saturating_add(usage));
        }
        let mut completed = turn.clone();
        completed.status = TurnStatus::Completed;
        completed.completed_at = Some(utcnow_str());
        if !self
            .store
            .finish(tenant, revision, &session, &completed, true, false)
            .await?
        {
            return Ok(false);
        }
        *turn = completed;
        channel.emit(SessionEventData::TurnCompleted {
            session_id: turn.session_id.clone(),
            turn_id: turn.id.clone(),
            turn: turn.clone(),
            usage: turn.usage,
        })?;
        channel.emit(SessionEventData::Idle { session })?;
        Ok(true)
    }
}

impl AgentRequestContext {
    async fn execute(
        &self,
        handler: &AgentSessionHandler,
        offset: usize,
        cancellation: CancellationToken,
    ) -> SessionResult<ResponsePayload> {
        handler.execution_turn(&self.identity).await?;
        let mut request = RequestPayload::try_from(self.request.clone())?;
        if let Some(tools) = self.request.agent.as_ref().and_then(|agent| agent.tools.as_deref()) {
            request.history_access = HistoryAccess::for_turn(&self.identity, tools).map(Arc::new);
            request.memory_access = MemoryAccess::for_turn(&self.identity, tools).map(Arc::new);
        }
        let relay = StreamRelay::session(
            self.identity.clone(),
            Arc::clone(&self.channel),
            offset,
            RelayLimits::with_event_bytes(self.exec.responses_config.max_stream_event_bytes),
        );
        Ok(ExecuteRequest::new(request, Arc::clone(&self.exec))
            .with_upstream_headers(self.headers.clone())
            .run_agent_session(relay, &self.identity, cancellation)
            .await?)
    }
}
