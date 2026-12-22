//! Session turn scheduling over the shared prepared inference and tool pipeline.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::OwnedSemaphorePermit;
use tokio_util::sync::CancellationToken;

use super::runtime::SessionChannel;
use http::HeaderMap;

use super::{AgentSessionHandler, SessionError, SessionResult};
use crate::executor::ExecutionContext;
use crate::executor::engine::execute_prepared;
use crate::executor::inference::UpstreamHeaders;
use crate::executor::persist::{TurnOutput, persist};
use crate::executor::prepare::prepare_execution;
use crate::executor::rehydrate::rehydrate;
use crate::executor::relay::{RelayLimits, StreamRelay};
use crate::types::agent_sessions::{
    AgentsRequestPayload, RequiredAction, SessionEventData, SessionItem, SessionResource, SessionStatus, SessionTurn,
    SessionTurnIdentity, TurnStatus,
};
use crate::types::io::OutputItem;
use crate::types::request_response::{RequestPayload, ResponsePayload};
use crate::utils::common::deserialize_from_str;
use crate::utils::common::utcnow_str;

const INPUT_POLL_INTERVAL: Duration = Duration::from_millis(200);

pub(super) struct AgentRequestContext {
    pub identity: SessionTurnIdentity,
    pub request: AgentsRequestPayload,
    pub channel: Arc<SessionChannel>,
    pub exec: Arc<ExecutionContext>,
    pub headers: HeaderMap,
    pub cancel: CancellationToken,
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
                    .finish_turn(tenant, turn, channel, TurnStatus::Cancelled, None)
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
        loop {
            let response = self.execute_round(&session, turn, context, permit.take()).await?;
            let Some(response) = response else {
                self.apply_pending(tenant, &mut session, turn, channel).await?;
                return self
                    .finish_turn(tenant, turn, channel, TurnStatus::Cancelled, None)
                    .await;
            };
            if let Some(usage) = response.usage {
                turn.usage = Some(turn.usage.unwrap_or_default().saturating_add(usage));
            }
            for output in response.output {
                if let OutputItem::FunctionCall(call) = output {
                    session.required_actions.push(RequiredAction::FunctionCall {
                        call_id: if call.call_id.starts_with("exec_") {
                            call.call_id
                        } else {
                            format!("exec_{}", call.call_id)
                        },
                        turn_id: turn.id.clone(),
                        name: call.name,
                        arguments: deserialize_from_str(&call.arguments)?,
                    });
                }
            }
            if !session.required_actions.is_empty() {
                turn.status = TurnStatus::Waiting;
                self.store.write_turn(turn).await?;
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
            ..
        } = context;
        let tenant = &identity.tenant_id;
        loop {
            let pending = self.apply_pending(tenant, session, turn, channel).await?;
            if pending.cancel || cancel.is_cancelled() {
                self.finish_turn(tenant, turn, channel, TurnStatus::Cancelled, None)
                    .await?;
                return Ok(true);
            }
            if session.required_actions.is_empty() {
                if pending.received {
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
            tokio::select! { () = cancel.cancelled() => {}, () = tokio::time::sleep(INPUT_POLL_INTERVAL) => {} }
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
        let offset = self
            .store
            .items(&session.id, true)
            .await?
            .into_iter()
            .filter(|record| record.item.turn_id == turn.id)
            .filter_map(|item| item.output_index)
            .max()
            .map_or(0, |index| index as usize + 1);
        let execution = async {
            // Waiting for client tools does not occupy an inference slot. A resumed round reacquires one.
            let _permit = match permit {
                Some(permit) => permit,
                None => self.runtime.acquire().await?,
            };
            context.execute(self, offset).await
        };
        tokio::pin!(execution);
        let cancellation = async {
            loop {
                if self.store.cancel_requested(&session.id, &turn.id).await? {
                    return SessionResult::Ok(());
                }
                tokio::select! { () = cancel.cancelled() => return Ok(()), () = tokio::time::sleep(INPUT_POLL_INTERVAL) => {} }
            }
        };
        tokio::pin!(cancellation);
        let result = tokio::select! {
            result = &mut cancellation => { result?; return Ok(None); },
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
        if !self.store.finish(tenant, revision, &session, &completed, true).await? {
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
    async fn execute(&self, handler: &AgentSessionHandler, offset: usize) -> SessionResult<ResponsePayload> {
        handler.execution_turn(&self.identity).await?;
        let request = RequestPayload::try_from(self.request.clone())?;
        let ctx = rehydrate(request, &self.exec, None).await?;
        let (ctx, tools) = prepare_execution(ctx, &self.exec, false).await?;
        let relay = StreamRelay::session(
            self.identity.clone(),
            Arc::clone(&self.channel),
            offset,
            RelayLimits::with_event_bytes(self.exec.responses_config.max_stream_event_bytes),
        );
        let auth = Some(Arc::new(UpstreamHeaders::Forwarded(self.headers.clone())));
        let (ctx, payload, tools) = execute_prepared(ctx, tools, &self.exec, auth, relay).await?;
        persist(
            ctx,
            TurnOutput::AgentSession(&payload, &self.identity),
            tools,
            &self.exec,
        )
        .await?;
        Ok(payload)
    }
}
