//! Durable session input admission and conversion to shared conversation input.

use crate::types::event::MessageStatus;
use crate::types::io::{InOutItem, OutputItem};
use std::collections::HashSet;
use std::sync::Arc;

use super::runtime::{SessionChannel, TurnTask};
use futures::future::BoxFuture;
use http::HeaderMap;

use super::{AgentSessionHandler, SessionError, SessionResult};
use crate::executor::ExecutionContext;
use crate::storage::types::agent_session::{Admission, PendingSessionRequest};
use crate::types::agent_sessions::events::{CreateSessionEvents, SessionInputEvent};
use crate::types::agent_sessions::requests::SessionRequestError;
use crate::types::agent_sessions::{
    RequiredAction, SessionEventData, SessionItem, SessionResource, SessionStatus, SessionTurn,
};
use crate::utils::common::uuid7_str;

pub(super) struct AppliedInput {
    pub cancel: bool,
    pub received: bool,
}

impl AgentSessionHandler {
    /// # Errors
    /// Returns an error for invalid events, an unknown session, or admission and execution failures.
    pub async fn submit(
        &self,
        tenant: String,
        id: &str,
        input: CreateSessionEvents,
        exec: Arc<ExecutionContext>,
        headers: HeaderMap,
        key: Option<&str>,
    ) -> SessionResult<()> {
        if input.events.is_empty() {
            return Err(
                SessionRequestError::invalid("At least one session input event is required.", Some("events")).into(),
            );
        }
        let key = key.map_or_else(|| uuid7_str("request_"), str::to_owned);
        for _ in 0..8 {
            let (mut session, revision) = self.current(&tenant, id).await?;
            let needs_resume = self.store.needs_resume(&tenant, id).await?;
            if needs_resume {
                self.runtime.cancel(id).await;
            }
            let duplicate = self.store.admitted(id, &key).await?;
            if duplicate && !needs_resume {
                return Ok(());
            }
            if !duplicate {
                self.validate_events(&session, &input).await?;
            }
            let idle = session.status == SessionStatus::Idle;
            let turn = (idle
                && input
                    .events
                    .iter()
                    .any(|event| matches!(event, SessionInputEvent::Message { .. })))
            .then(|| SessionTurn::new(&session));
            let slot = turn
                .map(|turn| self.runtime.reserve().map(|permit| (turn, permit)))
                .transpose()?;
            if slot.is_some() {
                session.status = SessionStatus::InProgress;
            }
            match self
                .store
                .admit(
                    &tenant,
                    revision,
                    &session,
                    slot.as_ref().map(|(turn, _)| turn),
                    &key,
                    &input,
                )
                .await?
            {
                Admission::Duplicate => return Ok(()),
                Admission::Resumed => return self.resume_waiting(tenant, session, exec, headers).await,
                Admission::Retry => {}
                Admission::Full => return Err(SessionError::Unavailable),
                Admission::Accepted => {
                    self.runtime.wake(id);
                    if let Some((turn, permit)) = slot {
                        let channel = self.runtime.channel(id, exec.responses_config.max_stream_event_bytes);
                        self.start_turn(TurnTask {
                            permit: Some(permit),
                            tenant,
                            session,
                            turn,
                            items: Vec::new(),
                            channel,
                            exec,
                            headers,
                        })
                        .await?;
                    }
                    return Ok(());
                }
            }
        }
        Err(SessionError::Conflict)
    }

    /// Starts a turn for messages still queued when a turn ends, such as a message sent with a cancel.
    /// It runs from the ending turn's task and starts the next one, so its future is boxed to break the recursion.
    pub(super) fn run_queued<'a>(
        &'a self,
        tenant: String,
        id: &'a str,
        exec: Arc<ExecutionContext>,
        headers: HeaderMap,
    ) -> BoxFuture<'a, SessionResult<()>> {
        Box::pin(async move {
            for _ in 0..8 {
                let (mut session, revision) = self.current(&tenant, id).await?;
                if session.status != SessionStatus::Idle || !self.store.has_queued_input(id).await? {
                    return Ok(());
                }
                let turn = SessionTurn::new(&session);
                let permit = self.runtime.reserve()?;
                session.status = SessionStatus::InProgress;
                let key = uuid7_str("request_");
                let input = CreateSessionEvents { events: Vec::new() };
                match self
                    .store
                    .admit(&tenant, revision, &session, Some(&turn), &key, &input)
                    .await?
                {
                    Admission::Retry => {}
                    Admission::Accepted => {
                        let channel = self.runtime.channel(id, exec.responses_config.max_stream_event_bytes);
                        let task = TurnTask {
                            permit: Some(permit),
                            tenant,
                            session,
                            turn,
                            items: Vec::new(),
                            channel,
                            exec,
                            headers,
                        };
                        return self.start_turn(task).await;
                    }
                    Admission::Duplicate | Admission::Resumed | Admission::Full => return Ok(()),
                }
            }
            Err(SessionError::Conflict)
        })
    }

    async fn resume_waiting(
        &self,
        tenant: String,
        session: SessionResource,
        exec: Arc<ExecutionContext>,
        headers: HeaderMap,
    ) -> SessionResult<()> {
        let turn = self
            .store
            .turns(&session.id)
            .await?
            .into_iter()
            .find(|turn| turn.completed_at.is_none())
            .ok_or(SessionError::Conflict)?;
        let (session, _) = self.current(&tenant, &session.id).await?;
        let channel = self
            .runtime
            .channel(&session.id, exec.responses_config.max_stream_event_bytes);
        self.start_turn(TurnTask {
            permit: None,
            tenant,
            session,
            turn,
            items: Vec::new(),
            channel,
            exec,
            headers,
        })
        .await
    }

    async fn validate_events(&self, session: &SessionResource, input: &CreateSessionEvents) -> SessionResult<()> {
        let mut received = HashSet::new();
        for pending in self.store.pending(&session.id).await? {
            for event in pending.input.events {
                if let SessionInputEvent::ToolResult { call_id, .. } = event {
                    received.insert(call_id);
                }
            }
        }
        for (event_index, event) in input.events.iter().enumerate() {
            match event {
                SessionInputEvent::Message { input } => {
                    if input.is_empty() {
                        return Err(SessionRequestError::invalid(
                            "agent.session.input.message must include at least one content item",
                            Some("events"),
                        )
                        .into());
                    }
                    for (index, message) in input.iter().enumerate() {
                        SessionItem::from_message(message.clone().into_input(event_index, index)?, "")?;
                    }
                }
                SessionInputEvent::ToolResult {
                    call_id,
                    turn_id,
                    success,
                    output,
                    error,
                } => {
                    if !received.insert(call_id.clone()) || !session.required_actions.iter().any(|action| matches!(action, RequiredAction::FunctionCall { call_id: expected, turn_id: expected_turn, .. } if call_id == expected && turn_id == expected_turn)) {
                        return Err(SessionRequestError::invalid("No matching required function call.", Some("events")).into());
                    }
                    SessionItem::from_tool_result(
                        call_id.clone(),
                        turn_id.clone(),
                        output.clone(),
                        *success,
                        error.clone(),
                    )?;
                }
                SessionInputEvent::Cancel => {}
            }
        }
        Ok(())
    }

    /// Applies every queued request in one transaction and presents its input once stored. `OpenAI` adds messages
    /// sent while calls wait after their results (requires-action cassette): results apply first, then every queued
    /// message in arrival order once no call is outstanding. Until then the messages stay queued as held.
    pub(super) async fn apply_pending(
        &self,
        tenant: &str,
        session: &mut SessionResource,
        turn: &SessionTurn,
        channel: &SessionChannel,
    ) -> SessionResult<AppliedInput> {
        let mut cancel = false;
        // Each item is paired with the completed call it answers.
        let mut items = Vec::new();
        let mut answered = Vec::new();
        let mut queued = Vec::new();
        for request in self.store.pending(&session.id).await? {
            cancel |= request.cancel_turn_id.as_deref() == Some(turn.id.as_str());
            let mut messages = Vec::new();
            for (event_index, event) in request.input.events.into_iter().enumerate() {
                match event {
                    SessionInputEvent::Cancel => {}
                    SessionInputEvent::Message { input } => messages.push((event_index, input)),
                    SessionInputEvent::ToolResult {
                        call_id,
                        turn_id,
                        output,
                        success,
                        error,
                    } => {
                        let (source, done) = self.complete_call(session, turn, &call_id, success).await?;
                        if !success {
                            self.store.mark_failed(&source, None).await?;
                        }
                        session.required_actions.retain(|action| !matches!(action, RequiredAction::FunctionCall { call_id: expected, .. } if expected == &call_id));
                        items.push(SessionItem::from_tool_result(call_id, turn_id, output, success, error)?);
                        answered.push(Some(done));
                    }
                }
            }
            queued.push((request.id, messages));
        }
        let release = session.required_actions.is_empty();
        if release {
            // Held messages arrived before every request still queued.
            let held = self.store.held(&session.id).await?.into_iter().map(|request| {
                let messages = request
                    .input
                    .events
                    .into_iter()
                    .enumerate()
                    .filter_map(|(index, event)| match event {
                        SessionInputEvent::Message { input } => Some((index, input)),
                        SessionInputEvent::ToolResult { .. } | SessionInputEvent::Cancel => None,
                    });
                (request.id, messages.collect())
            });
            queued.splice(0..0, held);
        }
        let mut acknowledged = Vec::new();
        for (id, messages) in queued {
            let mut events = Vec::new();
            for (event_index, input) in messages {
                if !release {
                    events.push(SessionInputEvent::Message { input });
                    continue;
                }
                for (index, message) in input.into_iter().enumerate() {
                    items.push(SessionItem::from_message(
                        message.into_input(event_index, index)?,
                        &turn.id,
                    )?);
                    answered.push(None);
                }
            }
            acknowledged.push(PendingSessionRequest {
                id,
                held: !events.is_empty(),
                input: CreateSessionEvents { events },
                cancel_turn_id: None,
            });
        }
        if acknowledged.is_empty() {
            return Ok(AppliedInput {
                cancel,
                received: false,
            });
        }
        let results = answered.iter().any(Option::is_some);
        let required_actions = results.then_some(session.required_actions.as_slice());
        let created = self
            .store
            .apply_requests(tenant, turn, &items, &acknowledged, required_actions)
            .await?;
        let received = !created.is_empty();
        for (done, item) in answered.into_iter().zip(created) {
            if let Some(done) = done {
                channel.emit(done)?;
            }
            channel.emit(SessionEventData::ItemAdded {
                session_id: turn.session_id.clone(),
                turn_id: turn.id.clone(),
                output_index: None,
                item,
            })?;
        }
        Ok(AppliedInput { cancel, received })
    }

    /// The stored call a tool result answers, and the event that presents it completed.
    async fn complete_call(
        &self,
        session: &SessionResource,
        turn: &SessionTurn,
        call_id: &str,
        success: bool,
    ) -> SessionResult<(String, SessionEventData)> {
        for reference in self
            .store
            .items(&session.id, true)
            .await?
            .into_iter()
            .filter(|record| record.item.turn_id == turn.id)
        {
            let mut item = reference.item;
            if let InOutItem::Output(OutputItem::FunctionCall(call)) = &mut item.data
                && call_id == call.call_id
            {
                call.status = MessageStatus::Completed;
                item.failed = !success;
                let done = SessionEventData::ItemDone {
                    session_id: session.id.clone(),
                    turn_id: turn.id.clone(),
                    output_index: reference.output_index,
                    item,
                };
                return Ok((reference.id, done));
            }
        }
        Err(SessionError::Unavailable)
    }
}
