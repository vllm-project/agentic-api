//! Durable session input admission and conversion to shared conversation input.

use std::collections::HashSet;
use std::sync::Arc;

use super::projection::SessionProjection;
use super::runtime::{SessionChannel, TurnTask};
use http::HeaderMap;

use super::{AgentSessionHandler, SessionError, SessionResult};
use crate::executor::ExecutionContext;
use crate::storage::models::agent_session_request::Admission;
use crate::types::agent_sessions::events::{CreateSessionEvents, SessionInputEvent};
use crate::types::agent_sessions::items::{SessionFunctionStatus, SessionItemData};
use crate::types::agent_sessions::requests::SessionRequestError;
use crate::types::agent_sessions::{
    RequiredAction, SessionContent, SessionItem, SessionResource, SessionStatus, SessionTurn,
};
use crate::types::io::input::{ToolCallOutput, ToolOutputContent};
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
            if self.store.admitted(id, &key).await? {
                return Ok(());
            }
            self.validate_events(&session, &input).await?;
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
                Admission::Retry => {}
                Admission::Full => return Err(SessionError::Unavailable),
                Admission::Accepted => {
                    if let Some((turn, permit)) = slot {
                        let channel = self.runtime.channel(id, exec.responses_config.max_stream_event_bytes);
                        self.start_turn(TurnTask {
                            permit,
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
        projection: &mut SessionProjection,
    ) -> SessionResult<AppliedInput> {
        let conversation = self
            .store
            .conversation(tenant, &session.id)
            .await?
            .ok_or(SessionError::Conflict)?;
        let mut applied = AppliedInput {
            cancel: false,
            received: false,
        };
        for request in self.store.pending(&session.id).await? {
            for (event_index, event) in request.input.events.into_iter().enumerate() {
                match event {
                    SessionInputEvent::Cancel => applied.cancel = true,
                    SessionInputEvent::Message { input } => {
                        let items = input
                            .into_iter()
                            .enumerate()
                            .map(|(index, message)| {
                                SessionItem::from_message(message.into_input(event_index, index)?, &turn.id)
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        self.append_input(&session.id, &conversation, &turn.id, items, channel)
                            .await?;
                        applied.received = true;
                    }
                    SessionInputEvent::ToolResult {
                        call_id,
                        turn_id,
                        output,
                        success,
                        error,
                    } => {
                        let source = projection.complete_call(&call_id, success, channel)?;
                        if !success {
                            self.store.mark_failed(&source, None).await?;
                        }
                        let output = success.then(|| tool_output(output)).transpose()?;
                        session.required_actions.retain(|action| !matches!(action, RequiredAction::FunctionCall { call_id: expected, .. } if expected == &call_id));
                        let item = SessionItem {
                            id: uuid7_str("fco_"),
                            turn_id,
                            data: SessionItemData::FunctionCallOutput {
                                call_id,
                                status: if success {
                                    SessionFunctionStatus::Completed
                                } else {
                                    SessionFunctionStatus::Failed
                                },
                                output,
                                error: if success { None } else { error },
                            },
                        };
                        self.append_input(&session.id, &conversation, &turn.id, vec![item], channel)
                            .await?;
                        self.set_status(
                            tenant,
                            &session.id,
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
}

fn tool_output(output: Option<ToolCallOutput>) -> SessionResult<Vec<SessionContent>> {
    match output {
        Some(ToolCallOutput::Text(text)) => Ok(vec![SessionContent::InputText { text }]),
        Some(ToolCallOutput::Content(parts)) => parts
            .into_iter()
            .map(|part| match part {
                ToolOutputContent::InputText(text) => Ok(SessionContent::InputText { text: text.text }),
                ToolOutputContent::InputImage(image) => image
                    .image_url
                    .map(|image_url| SessionContent::InputImage { image_url })
                    .ok_or(SessionError::Unavailable),
                ToolOutputContent::InputFile(_) => Err(SessionRequestError::invalid(
                    "Session tool results do not accept input_file.",
                    Some("events"),
                )
                .into()),
            })
            .collect(),
        None => Ok(Vec::new()),
    }
}
