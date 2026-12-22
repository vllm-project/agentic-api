//! Session turn scheduling. Inference and tool execution stay in `ExecuteRequest`.

use std::sync::Arc;
use std::time::Duration;

use either::Either;
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use super::projection::SessionProjection;
use super::runtime::SessionChannel;
use http::HeaderMap;

use super::{AgentSessionHandler, SessionError, SessionResult};
use crate::executor::{ExecuteRequest, ExecutionContext};
use crate::types::agent_sessions::items::SessionItemData;
use crate::types::agent_sessions::{
    RequiredAction, SessionEventData, SessionItem, SessionResource, SessionStatus, SessionTurn, TurnStatus,
};
use crate::types::request_response::ResponsePayload;
use crate::utils::common::utcnow_str;

const INPUT_POLL_INTERVAL: Duration = Duration::from_millis(200);

pub(super) struct TurnContext<'a> {
    pub tenant: &'a str,
    pub initial: &'a SessionResource,
    pub channel: &'a SessionChannel,
    pub exec: Arc<ExecutionContext>,
    pub headers: HeaderMap,
    pub cancel: &'a CancellationToken,
}

impl AgentSessionHandler {
    pub(super) async fn run_turn(
        &self,
        context: &TurnContext<'_>,
        turn: &mut SessionTurn,
        items: Vec<SessionItem>,
    ) -> SessionResult<()> {
        let TurnContext {
            tenant,
            initial,
            channel,
            ..
        } = context;
        let mut session = (*initial).clone();
        let id = &initial.id;
        channel.emit(SessionEventData::TurnCreated {
            session_id: id.clone(),
            turn_id: turn.id.clone(),
            turn: turn.clone(),
        })?;
        let conversation = self
            .store
            .conversation(tenant, id)
            .await?
            .ok_or(SessionError::Conflict)?;
        self.append_input(id, &conversation, &turn.id, items, channel).await?;
        let mut projection = SessionProjection::new(id, &turn.id);
        let pending = self
            .apply_pending(tenant, &mut session, turn, channel, &mut projection)
            .await?;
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
        loop {
            let response = self
                .execute_round(&session, &conversation, &mut projection, context)
                .await?;
            let Some(response) = response else {
                self.apply_pending(tenant, &mut session, turn, channel, &mut projection)
                    .await?;
                return self
                    .finish_turn(tenant, turn, channel, TurnStatus::Cancelled, None)
                    .await;
            };
            if let Some(usage) = response.usage {
                turn.usage = Some(turn.usage.unwrap_or_default().saturating_add(usage));
            }
            for output in response.output {
                let source_id = output.id().map(str::to_owned);
                if let Some(item) = projection.item(output)? {
                    if let SessionItemData::FunctionCall {
                        call_id,
                        name,
                        arguments,
                        ..
                    } = item.data
                    {
                        session.required_actions.push(RequiredAction::FunctionCall {
                            call_id,
                            turn_id: turn.id.clone(),
                            name,
                            arguments,
                        });
                    }
                    self.store
                        .link_item(id, &turn.id, &source_id.ok_or(SessionError::Unavailable)?, false)
                        .await?;
                }
            }
            if !session.required_actions.is_empty() {
                turn.status = TurnStatus::Waiting;
                self.store.write_turn(turn).await?;
                let current = self
                    .set_status(
                        tenant,
                        id,
                        SessionStatus::RequiresAction,
                        session.required_actions.clone(),
                        None,
                    )
                    .await?;
                channel.emit(SessionEventData::RequiresAction { session: current })?;
            }
            if self
                .wait_for_input(context, &mut session, turn, &mut projection)
                .await?
            {
                return Ok(());
            }
        }
    }

    /// Returns true when the turn has reached a terminal state.
    async fn wait_for_input(
        &self,
        context: &TurnContext<'_>,
        session: &mut SessionResource,
        turn: &mut SessionTurn,
        projection: &mut SessionProjection,
    ) -> SessionResult<bool> {
        let TurnContext {
            tenant,
            channel,
            cancel,
            ..
        } = context;
        loop {
            let pending = self.apply_pending(tenant, session, turn, channel, projection).await?;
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
                            .set_status(tenant, &session.id, SessionStatus::InProgress, Vec::new(), None)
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
        conversation: &str,
        projection: &mut SessionProjection,
        context: &TurnContext<'_>,
    ) -> SessionResult<Option<ResponsePayload>> {
        let TurnContext {
            channel,
            exec,
            headers,
            cancel,
            ..
        } = context;
        let mut request = session.agent.request();
        request.conversation = Some(conversation.into());
        request.store = true;
        let execution = ExecuteRequest::new(request, Arc::clone(exec))
            .with_upstream_headers(headers.clone())
            .run();
        tokio::pin!(execution);
        let cancellation = async {
            loop {
                if self.store.cancel_requested(&session.id).await? {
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
        let Either::Right(mut stream) = result else {
            return Err(SessionError::Unavailable);
        };
        let mut completed = None;
        loop {
            let chunk = tokio::select! {
                result = &mut cancellation => { result?; return Ok(None); },
                chunk = stream.next() => chunk,
            };
            let Some(chunk) = chunk else {
                break;
            };
            for line in chunk.lines() {
                if let Some(response) = projection.project(line, channel)? {
                    completed = Some(response);
                }
            }
        }
        completed.map(Some).ok_or(SessionError::Unavailable)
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
            .finish_if_empty(tenant, revision, &session, &completed)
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
