//! Managed-session orchestration over the shared Responses execution path.

mod execution;
mod input;
pub(crate) mod multi_agent;
mod notes;
mod runtime;
mod stores;
pub use crate::storage::types::agent_session::AgentRecordType;
use crate::types::agent_sessions::history::Enrollment;
#[cfg(test)]
mod tests;

use either::Either;
use http::HeaderMap;
use serde_json::Error as JsonError;
use std::collections::HashMap;
use std::sync::Arc;

use crate::executor::ExecutorResult;
use crate::executor::request::RequestContext;
use crate::executor::{ExecutionContext, ExecutorError};
use crate::storage::{AgentStore, ResponseCheckpoint, ResponseMetadata, StorageError};
use crate::types::agent_sessions::SessionSubagent;
use crate::types::agent_sessions::SessionTurnIdentity;
use crate::types::agent_sessions::items::execution_id;
use crate::types::agent_sessions::requests::SessionRequestError;
use crate::types::agent_sessions::tools::AgentTool;
use crate::types::agent_sessions::{
    AgentsRequestPayload, ReviewMode, SessionEnvironment, SessionEventData, SessionItem, SessionResource,
    SessionStatus, SessionTurn, SpendControl, UpdateSession,
};
use crate::types::conversations::ConversationMetadata;
use crate::types::io::{InOutItem, InputItem, McpCall, OutputItem};
use crate::types::tools::mcp_result_text;
use crate::types::{ReasoningEffortLevel, RequestField, ServiceTier};
use crate::utils::common::{deserialize_from_str, utcnow_str, uuid7_str};
use rmcp::model::CallToolResult;

pub use runtime::SessionSubscription;
use runtime::TurnTask;

pub type SessionResult<T> = Result<T, SessionError>;

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error(transparent)]
    Request(#[from] SessionRequestError),
    #[error("No managed agent {kind} found: {id}")]
    NotFound { kind: &'static str, id: String },
    #[error("No subagent found in this session")]
    SubagentNotFound,
    #[error("No turn found for this subagent")]
    SubagentTurnNotFound,
    #[error("Session changed while the request was being processed")]
    Conflict,
    #[error("Memory revision changed.")]
    NoteChanged,
    #[error("This session has failed and cannot accept new events.")]
    Failed,
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Executor(Box<ExecutorError>),
    #[error("Session serialization failed")]
    Serialization(#[from] JsonError),
    #[error("Session execution capacity is unavailable")]
    Unavailable,
}

impl From<ExecutorError> for SessionError {
    fn from(error: ExecutorError) -> Self {
        Self::Executor(Box::new(error))
    }
}

#[derive(Clone, Debug)]
pub struct AgentSessionHandler {
    store: AgentStore,
    runtime: Arc<runtime::SessionRuntime>,
}

impl AgentSessionHandler {
    #[must_use]
    pub fn new(store: AgentStore) -> Self {
        Self {
            store,
            runtime: Arc::new(runtime::SessionRuntime::default()),
        }
    }

    /// # Errors
    /// Returns an error if the session is missing, belongs to another tenant, or storage fails.
    pub async fn retrieve(&self, tenant: &str, id: &str) -> SessionResult<SessionResource> {
        self.current(tenant, id).await.map(|(session, _)| session)
    }

    async fn current(&self, tenant: &str, id: &str) -> SessionResult<(SessionResource, i64)> {
        self.store.recover_session(tenant, id).await?;
        match self.store.get(tenant, id).await? {
            Some((session, revision, false)) => Ok((session, revision)),
            Some((_, _, true)) => Err(SessionError::NotFound {
                kind: "session",
                id: id.into(),
            }),
            None => Err(SessionError::NotFound {
                kind: "resource",
                id: id.into(),
            }),
        }
    }

    /// # Errors
    /// Returns an error if storage fails.
    pub async fn list(&self, tenant: &str) -> SessionResult<Vec<SessionResource>> {
        Ok(self.store.list(tenant).await?)
    }

    /// # Errors
    /// Returns an error for invalid input, unavailable execution capacity, or persistence failures.
    pub async fn create(
        &self,
        tenant: String,
        request: AgentsRequestPayload,
        exec: Arc<ExecutionContext>,
        headers: HeaderMap,
    ) -> SessionResult<(SessionResource, Option<SessionSubscription>)> {
        request.validate()?;
        let mut agent = request
            .agent
            .into_option()
            .ok_or_else(|| SessionRequestError::invalid("agent or agent_id must be provided", None))?
            .into_configuration()?;
        let enrollment = Enrollment::resolve(&mut agent.tools);
        let now = utcnow_str();
        let session = SessionResource {
            id: uuid7_str("sess_"),
            object: "agent.session".into(),
            created_at: now,
            last_active_at: now,
            expires_after: None,
            status: SessionStatus::InProgress,
            required_actions: Vec::new(),
            error: None,
            agent,
            environment: SessionEnvironment::None,
            metadata: request.metadata.unwrap_or_default(),
            vault_ids: Vec::new(),
            usage: None,
            spend_control: SpendControl::default(),
            review: ReviewMode::None,
        };
        let input = request.input.ok_or_else(|| {
            SessionRequestError::invalid("conversation-only sessions currently require initial input", None)
        })?;
        let turn = SessionTurn::new(&session);
        let (context, items) = input.into_initial(&turn.id)?;
        let channel = self
            .runtime
            .channel(&session.id, exec.responses_config.max_stream_event_bytes);
        let subscription = request.stream.then(|| channel.subscribe(true));
        let permit = self.runtime.reserve()?;
        channel.emit(SessionEventData::Created {
            session: session.clone(),
        })?;
        self.store
            .create(&tenant, &session, &turn, &context, &enrollment)
            .await
            .map_err(|error| stores::enrollment_error(error, &session.agent.tools))?;
        if let Err(error) = self
            .start_turn(TurnTask {
                permit: Some(permit),
                tenant: tenant.clone(),
                session: session.clone(),
                turn,
                items,
                channel,
                exec,
                headers,
            })
            .await
        {
            self.store.discard(&tenant, &session.id, &enrollment).await?;
            return Err(error);
        }
        Ok((session, subscription))
    }

    /// # Errors
    /// Returns an error for invalid fields, a missing session, or a conflicting update.
    pub async fn update(&self, tenant: &str, id: &str, request: UpdateSession) -> SessionResult<SessionResource> {
        SessionRequestError::reject_unknown(&request.extra, "")?;
        if let Some(metadata) = request.metadata.as_ref() {
            metadata.ensure_within_limits().map_err(SessionRequestError::from)?;
        }
        if request.agent.is_null() {
            return Err(SessionRequestError::null_object("agent").into());
        }
        if let Some(agent) = request.agent.as_ref() {
            SessionRequestError::reject_unknown(&agent.extra, "agent.")?;
            if let Some(tools) = agent.tools.as_ref() {
                AgentTool::validate_all(tools)?;
            }
            if agent.reasoning.is_null() {
                return Err(SessionRequestError::null_object("agent.reasoning").into());
            }
            if let Some(reasoning) = agent.reasoning.as_ref() {
                SessionRequestError::reject_unknown(&reasoning.extra, "agent.reasoning.")?;
            }
        }
        for _ in 0..8 {
            let (mut session, revision) = self.current(tenant, id).await?;
            match &request.metadata {
                RequestField::Value(metadata) => session.metadata.clone_from(metadata),
                RequestField::Null => session.metadata = ConversationMetadata::new(),
                RequestField::Missing => {}
            }
            if let Some(agent) = request.agent.as_ref() {
                match &agent.model {
                    RequestField::Value(model) => session.agent.model.clone_from(model),
                    RequestField::Null => {
                        return Err(SessionRequestError::invalid(
                            "A session model must remain set.",
                            Some("agent.model"),
                        )
                        .into());
                    }
                    RequestField::Missing => {}
                }
                if let Some(reasoning) = agent.reasoning.as_ref() {
                    match reasoning.effort {
                        RequestField::Value(effort) => session.agent.reasoning.effort = effort,
                        RequestField::Null => session.agent.reasoning.effort = ReasoningEffortLevel::Medium,
                        RequestField::Missing => {}
                    }
                }
                match agent.service_tier {
                    RequestField::Value(tier) => session.agent.service_tier = tier,
                    RequestField::Null => session.agent.service_tier = ServiceTier::Auto,
                    RequestField::Missing => {}
                }
                match &agent.tools {
                    RequestField::Value(tools) => {
                        let previous = session.agent.tools.iter().find_map(|tool| match tool {
                            AgentTool::History(history) => history.store_id.clone(),
                            _ => None,
                        });
                        let memory = AgentTool::memory(&session.agent.tools).and_then(|tool| tool.store_id.clone());
                        session.agent.tools = tools.iter().cloned().map(AgentTool::with_defaults).collect();
                        for tool in &mut session.agent.tools {
                            if let AgentTool::History(history) = tool
                                && history.store_id.is_none()
                            {
                                history.store_id.clone_from(&previous);
                            } else if let AgentTool::Memory(tool) = tool
                                && tool.store_id.is_none()
                                && tool.memory_store_id.is_none()
                            {
                                tool.store_id.clone_from(&memory);
                            }
                        }
                    }
                    RequestField::Null => session.agent.tools.clear(),
                    RequestField::Missing => {}
                }
            }
            let enrollment = request
                .agent
                .as_ref()
                .filter(|agent| !agent.tools.is_missing())
                .map(|_| Enrollment::resolve(&mut session.agent.tools));
            if self
                .store
                .update(tenant, revision, &session, enrollment.as_ref())
                .await
                .map_err(|error| stores::enrollment_error(error, &session.agent.tools))?
            {
                return Ok(session);
            }
        }
        Err(SessionError::Conflict)
    }

    /// # Errors
    /// Returns an error for an unknown session or a persistence failure.
    pub async fn delete(&self, tenant: &str, id: &str) -> SessionResult<()> {
        // Resolve ownership before touching a live task.
        if self.store.get(tenant, id).await?.is_none() {
            return Err(SessionError::NotFound {
                kind: "resource",
                id: id.into(),
            });
        }
        self.runtime.cancel(id).await;
        self.store.delete(tenant, id).await?;
        Ok(())
    }

    /// # Errors
    /// Returns an error for an unknown session or a persistence failure.
    pub async fn turns(&self, tenant: &str, id: &str) -> SessionResult<Vec<SessionTurn>> {
        self.retrieve(tenant, id).await?;
        Ok(self.store.turns(id).await?)
    }

    /// Retrieves either a root or a child turn after checking session ownership.
    /// # Errors
    /// Returns not-found for an unknown session or turn, or a storage failure.
    pub async fn turn(&self, tenant: &str, id: &str, turn_id: &str) -> SessionResult<SessionTurn> {
        self.retrieve(tenant, id).await?;
        self.store
            .turn(id, turn_id)
            .await?
            .ok_or_else(|| SessionError::NotFound {
                kind: "turn",
                id: turn_id.into(),
            })
    }

    /// Lists the session's subagents and their accumulated usage.
    /// # Errors
    /// Returns not-found for a foreign or unknown session.
    pub async fn subagents(&self, tenant: &str, id: &str) -> SessionResult<Vec<SessionSubagent>> {
        self.retrieve(tenant, id).await?;
        Ok(self.store.subagents(id).await?)
    }

    /// Retrieve the items owned by a subagent.
    /// # Errors
    /// Returns not-found for a foreign or unknown session, subagent, or turn.
    pub async fn subagent_items(
        &self,
        tenant: &str,
        id: &str,
        subagent: &str,
        turn: Option<&str>,
    ) -> SessionResult<Vec<SessionItem>> {
        self.retrieve(tenant, id).await?;
        if !self.store.has_subagent(id, subagent).await? {
            return Err(SessionError::SubagentNotFound);
        }
        if let Some(turn) = turn
            && self
                .store
                .turn(id, turn)
                .await?
                .is_none_or(|turn| turn.subagent_id.as_deref() != Some(subagent))
        {
            return Err(SessionError::SubagentTurnNotFound);
        }
        Ok(self.store.subagent_items(id, subagent, turn).await?)
    }

    /// # Errors
    /// Returns an error for an unknown session, unavailable history, or a persistence failure.
    pub async fn items(&self, tenant: &str, id: &str) -> SessionResult<Vec<SessionItem>> {
        self.retrieve(tenant, id).await?;
        Ok(self
            .store
            .items(id, false)
            .await?
            .into_iter()
            .map(|record| record.item)
            .collect())
    }

    /// # Errors
    /// Returns an error if the session is missing or storage is unavailable.
    pub async fn subscribe(&self, tenant: &str, id: &str, max_bytes: usize) -> SessionResult<SessionSubscription> {
        self.retrieve(tenant, id).await?;
        Ok(self.runtime.channel(id, max_bytes).subscribe(false))
    }

    pub fn begin_shutdown(&self) {
        self.runtime.begin_shutdown();
    }

    /// Recover interrupted turns whose gateway owner stopped renewing its lease.
    /// Waiting client calls retain their required actions and resume on client input.
    /// # Errors
    /// Returns an error if recovery cannot read or update session storage.
    pub async fn recover(&self) -> SessionResult<usize> {
        Ok(self.store.recover().await?)
    }

    pub async fn shutdown(&self) {
        self.runtime.shutdown().await;
    }
}

impl AgentSessionHandler {
    pub(crate) async fn rehydrate(&self, ctx: &mut RequestContext) -> ExecutorResult<ResponseCheckpoint> {
        let session_id = ctx
            .original_request
            .session_id
            .as_deref()
            .ok_or_else(|| ExecutorError::InvalidRequest("session_id is required for agent rehydration".into()))?;
        let (mut checkpoint, items, status) = self.store.rehydrate(session_id).await?;
        if let Some(tree) = &mut checkpoint.metadata.multi_agent_tree {
            multi_agent::SessionAgentRun::restore_terminal_turn(tree, status);
        }
        let answered = SessionItem::answered_calls(&items);
        if let Some(tree) = &checkpoint.metadata.multi_agent_tree {
            let calls: HashMap<_, _> = tree
                .client_calls
                .iter()
                .filter(|call| !call.resolved)
                .map(|call| (execution_id(call.call_id.as_str()), call.call_id.as_str()))
                .collect();
            let mut input: Vec<_> = self
                .store
                .continuation_input(session_id)
                .await?
                .into_iter()
                .map(|item| item.data)
                .collect();
            input.extend(
                items
                    .iter()
                    .filter_map(|item| item.unanswered_failure(&answered))
                    .filter(|item| item.output_call_id().is_some_and(|id| calls.contains_key(id)))
                    .map(InOutItem::Input),
            );
            SessionItem::rebind_call_outputs(&mut input, &calls);
            ctx.new_input_items = input;
            return Ok(checkpoint);
        }
        let mut history = Vec::with_capacity(items.len());
        for mut item in items {
            let result = item.unanswered_failure(&answered);
            // Session MCP results are structured; the model reads their text, as Responses gives it.
            if let InOutItem::Output(OutputItem::McpCall(McpCall {
                output: Some(output), ..
            })) = &mut item.data
                && let Ok(text) =
                    deserialize_from_str::<CallToolResult>(output).and_then(|result| mcp_result_text(&result))
            {
                *output = text;
            }
            history.push(item.data);
            // Lower results only in the inference copy; no fabricated tool output is stored.
            history.extend(result.map(InOutItem::Input));
        }
        checkpoint.history = InOutItem::into_input_items(history);
        Ok(checkpoint)
    }

    pub(crate) async fn persist(
        &self,
        identity: &SessionTurnIdentity,
        items: Vec<InOutItem>,
        metadata: &ResponseMetadata,
        failures: &HashMap<String, String>,
    ) -> ExecutorResult<()> {
        let turn = self.execution_turn(identity).await?;
        let items = Self::session_items(items, &turn.id, failures)?;
        self.store.persist(identity, &turn, &items, Some(metadata)).await?;
        Ok(())
    }

    fn session_items(
        items: Vec<InOutItem>,
        turn: &str,
        failures: &HashMap<String, String>,
    ) -> ExecutorResult<Vec<Either<SessionItem, InOutItem>>> {
        let items = SessionItem::order_turn(items)
            .into_iter()
            .map(|item| {
                let call_id = match &item {
                    InOutItem::Output(OutputItem::FunctionCall(call)) => Some(&call.call_id),
                    InOutItem::Input(InputItem::FunctionCallOutput(output)) => Some(&output.call_id),
                    _ => None,
                };
                let error = call_id.and_then(|id| failures.get(id));
                match SessionItem::from_canonical(item.clone(), turn)? {
                    Some(mut public) => {
                        if let Some(error) = error {
                            public.failed = true;
                            public.tool_error = Some(error.clone());
                        }
                        Ok(Either::Left(public))
                    }
                    None => Ok(Either::Right(item)),
                }
            })
            .collect::<Result<Vec<_>, SessionRequestError>>()
            .map_err(|_| StorageError::Validation("unsupported session item".into()))?;
        Ok(items)
    }

    async fn execution_turn(&self, identity: &SessionTurnIdentity) -> ExecutorResult<SessionTurn> {
        let owner = self.store.get(&identity.tenant_id, &identity.session_id).await?;
        if !owner.is_some_and(|(session, _, deleted)| !deleted && session.agent.id == identity.agent_id) {
            return Err(StorageError::not_found("Session", &identity.session_id).into());
        }
        self.store
            .turn(&identity.session_id, &identity.turn_id)
            .await?
            .filter(|turn| {
                turn.agent_id == identity.agent_id && turn.subagent_id.is_none() && turn.completed_at.is_none()
            })
            .ok_or_else(|| ExecutorError::Conflict("session turn is no longer active".into()))
    }
}
