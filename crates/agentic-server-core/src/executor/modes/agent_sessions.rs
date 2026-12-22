//! Managed-session orchestration over the shared Responses execution path.

mod execution;
mod input;
mod projection;
mod runtime;

use http::HeaderMap;
use serde_json::Error as JsonError;
use std::collections::BTreeMap;
use std::sync::Arc;

use super::ConversationHandler;
use crate::executor::{ExecutionContext, ExecutorError};
use crate::storage::agent_sessions::AgentSessionStore;
use crate::storage::{DbPool, StorageError};
use crate::types::DEFAULT_TENANT_ID;
use crate::types::agent_sessions::requests::SessionRequestError;
use crate::types::agent_sessions::tools::AgentTool;
use crate::types::agent_sessions::{
    CreateSession, ReviewMode, SessionEnvironment, SessionEventData, SessionItem, SessionResource, SessionStatus,
    SessionTurn, SpendControl, UpdateSession,
};
use crate::types::io::InOutItem;
use crate::types::{ReasoningEffortLevel, RequestField, ServiceTier};
use crate::utils::common::{utcnow_str, uuid7_str};

pub use runtime::SessionSubscription;
use runtime::TurnTask;

pub type SessionResult<T> = Result<T, SessionError>;

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error(transparent)]
    Request(#[from] SessionRequestError),
    #[error("No managed agent {kind} found: {id}")]
    NotFound { kind: &'static str, id: String },
    #[error("Session changed while the request was being processed")]
    Conflict,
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
    store: AgentSessionStore,
    history: ConversationHandler,
    runtime: Arc<runtime::SessionRuntime>,
}

impl AgentSessionHandler {
    #[must_use]
    pub fn new(pool: Arc<DbPool>, history: ConversationHandler) -> Self {
        Self {
            store: AgentSessionStore::new(pool),
            history,
            runtime: Arc::new(runtime::SessionRuntime::default()),
        }
    }

    /// # Errors
    /// Returns an error if the session is missing, belongs to another tenant, or storage fails.
    pub async fn retrieve(&self, tenant: &str, id: &str) -> SessionResult<SessionResource> {
        self.current(tenant, id).await.map(|(session, _)| session)
    }

    async fn current(&self, tenant: &str, id: &str) -> SessionResult<(SessionResource, i64)> {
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
        request: CreateSession,
        exec: Arc<ExecutionContext>,
        headers: HeaderMap,
    ) -> SessionResult<(SessionResource, Option<SessionSubscription>)> {
        request.validate()?;
        let agent = request
            .agent
            .into_option()
            .ok_or_else(|| SessionRequestError::invalid("agent or agent_id must be provided", None))?
            .into_configuration()?;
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
        let conversation = self.initialize_history(context).await?;
        self.store.create(&tenant, &conversation, &session).await?;
        self.store.write_turn(&turn).await?;
        channel.emit(SessionEventData::Created {
            session: session.clone(),
        })?;
        self.start_turn(TurnTask {
            permit,
            tenant,
            session: session.clone(),
            turn,
            items,
            channel,
            exec,
            headers,
        })
        .await?;
        Ok((session, subscription))
    }

    async fn initialize_history(&self, context: Vec<InOutItem>) -> SessionResult<String> {
        let conversation = self.history.create(DEFAULT_TENANT_ID, &BTreeMap::new(), &[]).await?;
        let mut items = context.into_iter();
        loop {
            let batch: Vec<_> = items.by_ref().take(20).collect();
            if batch.is_empty() {
                break;
            }
            if let Err(error) = self
                .history
                .create_items(DEFAULT_TENANT_ID, &conversation.conversation_id, batch)
                .await
            {
                self.history
                    .delete(DEFAULT_TENANT_ID, &conversation.conversation_id)
                    .await?;
                return Err(error.into());
            }
        }
        Ok(conversation.conversation_id)
    }

    /// # Errors
    /// Returns an error for invalid fields, a missing session, or a conflicting update.
    pub async fn update(&self, tenant: &str, id: &str, request: UpdateSession) -> SessionResult<SessionResource> {
        SessionRequestError::reject_unknown(&request.extra, "")?;
        if request.agent.is_null() {
            return Err(SessionRequestError::null_object("agent").into());
        }
        if let Some(agent) = request.agent.as_ref() {
            SessionRequestError::reject_unknown(&agent.extra, "agent.")?;
            if let Some(tools) = agent.tools.as_ref() {
                for (index, tool) in tools.iter().enumerate() {
                    tool.validate(index)?;
                }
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
                RequestField::Null => session.metadata.clear(),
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
                        session.agent.tools = tools.iter().cloned().map(AgentTool::with_defaults).collect();
                    }
                    RequestField::Null => session.agent.tools.clear(),
                    RequestField::Missing => {}
                }
            }
            if self.store.update(tenant, revision, &session).await? {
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
        let conversation = self.store.conversation(tenant, id).await?;
        self.store.delete(tenant, id).await?;
        if let Some(conversation) = conversation {
            self.history.delete(DEFAULT_TENANT_ID, &conversation).await?;
        }
        Ok(())
    }

    /// # Errors
    /// Returns an error for an unknown session or a persistence failure.
    pub async fn turns(&self, tenant: &str, id: &str) -> SessionResult<Vec<SessionTurn>> {
        self.retrieve(tenant, id).await?;
        Ok(self.store.turns(id).await?)
    }

    /// # Errors
    /// Returns an error for an unknown session, unavailable history, or a persistence failure.
    pub async fn items(&self, tenant: &str, id: &str) -> SessionResult<Vec<SessionItem>> {
        self.retrieve(tenant, id).await?;
        let conversation = self
            .store
            .conversation(tenant, id)
            .await?
            .ok_or(SessionError::Conflict)?;
        let references = self.store.items(id, false).await?;
        let mut items = Vec::new();
        for reference in references {
            let canonical = self
                .history
                .retrieve_item(DEFAULT_TENANT_ID, &conversation, &reference.id)
                .await?;
            if let Some(mut item) = SessionItem::from_canonical(canonical, &reference.turn_id)? {
                if reference.failed {
                    item.apply_tool_error(reference.tool_error);
                }
                items.push(item);
            }
        }
        Ok(items)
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

    pub async fn shutdown(&self) {
        self.runtime.shutdown().await;
    }
}
