//! Durable session input admission and conversion to shared conversation input.

use crate::types::event::MessageStatus;
use crate::types::io::{InOutItem, InputItem, OutputItem};
use std::collections::HashSet;
use std::sync::Arc;

use super::runtime::{SessionChannel, TurnTask};
use http::HeaderMap;

use super::{AgentSessionHandler, SessionError, SessionResult};
use crate::executor::ExecutionContext;
use crate::storage::types::agent_session::Admission;
use crate::types::agent_sessions::events::{CreateSessionEvents, SessionInputEvent};
use crate::types::agent_sessions::requests::SessionRequestError;
use crate::types::agent_sessions::{
    RequiredAction, SessionEventData, SessionItem, SessionResource, SessionStatus, SessionTurn,
};
use crate::types::io::input::{FunctionToolResultMessage, ToolCallOutput, ToolOutputContent};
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
                    ..
                } => {
                    if !received.insert(call_id.clone()) || !session.required_actions.iter().any(|action| matches!(action, RequiredAction::FunctionCall { call_id: expected, turn_id: expected_turn, .. } if call_id == expected && turn_id == expected_turn)) {
                        return Err(SessionRequestError::invalid("No matching required function call.", Some("events")).into());
                    }
                    if *success {
                        tool_output(output.clone())?;
                    }
                }
                SessionInputEvent::Cancel => {}
            }
        }
        Ok(())
    }

    pub(super) async fn apply_pending(
        &self,
        tenant: &str,
        session: &mut SessionResource,
        turn: &SessionTurn,
        channel: &SessionChannel,
    ) -> SessionResult<AppliedInput> {
        let mut applied = AppliedInput {
            cancel: false,
            received: false,
        };
        for request in self.store.pending(&session.id).await? {
            applied.cancel |= request.cancel_turn_id.as_deref() == Some(turn.id.as_str());
            for (event_index, event) in request.input.events.into_iter().enumerate() {
                match event {
                    SessionInputEvent::Cancel => {}
                    SessionInputEvent::Message { input } => {
                        let items = input
                            .into_iter()
                            .enumerate()
                            .map(|(index, message)| {
                                SessionItem::from_message(message.into_input(event_index, index)?, &turn.id)
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        self.append_input(tenant, turn, items, channel).await?;
                        applied.received = true;
                    }
                    SessionInputEvent::ToolResult {
                        call_id,
                        turn_id,
                        output,
                        success,
                        error,
                    } => {
                        let source = self.complete_call(session, turn, &call_id, success, channel).await?;
                        if !success {
                            self.store.mark_failed(&source, None).await?;
                        }
                        let error = (!success).then(|| error.unwrap_or_else(|| "Tool call failed.".into()));
                        let output = if success {
                            tool_output(output)?
                        } else {
                            ToolCallOutput::Text(error.clone().unwrap_or_default())
                        };
                        session.required_actions.retain(|action| !matches!(action, RequiredAction::FunctionCall { call_id: expected, .. } if expected == &call_id));
                        let id = uuid7_str("fco_");
                        let item = SessionItem {
                            id: id.clone(),
                            turn_id,
                            data: InOutItem::Input(InputItem::FunctionCallOutput(FunctionToolResultMessage {
                                id: Some(id),
                                call_id,
                                status: Some(MessageStatus::Completed),
                                output,
                            })),
                            failed: !success,
                            tool_error: error,
                        };
                        self.append_input(tenant, turn, vec![item], channel).await?;
                        self.set_status(
                            tenant,
                            turn,
                            SessionStatus::RequiresAction,
                            session.required_actions.clone(),
                            None,
                        )
                        .await?;
                        applied.received = true;
                    }
                }
            }
            self.store.acknowledge(&request.id).await?;
        }
        Ok(applied)
    }
    async fn complete_call(
        &self,
        session: &SessionResource,
        turn: &SessionTurn,
        call_id: &str,
        success: bool,
        channel: &SessionChannel,
    ) -> SessionResult<String> {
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
                channel.emit(SessionEventData::ItemDone {
                    session_id: session.id.clone(),
                    turn_id: turn.id.clone(),
                    output_index: reference.output_index,
                    item,
                })?;
                return Ok(reference.id);
            }
        }
        Err(SessionError::Unavailable)
    }
}

fn tool_output(output: Option<ToolCallOutput>) -> SessionResult<ToolCallOutput> {
    let output = output.unwrap_or_else(|| ToolCallOutput::Content(Vec::new()));
    if let ToolCallOutput::Content(parts) = &output {
        for part in parts {
            match part {
                ToolOutputContent::InputText(_) => {}
                ToolOutputContent::InputImage(image) if image.image_url.is_some() => {}
                _ => {
                    return Err(SessionRequestError::invalid(
                        "Unsupported session tool result content.",
                        Some("events"),
                    )
                    .into());
                }
            }
        }
    }
    Ok(output)
}
