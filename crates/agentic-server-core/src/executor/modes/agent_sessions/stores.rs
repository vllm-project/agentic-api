//! Management operations use the same project owner and error boundary as Sessions.

use std::sync::Arc;

use futures::future::BoxFuture;

use super::{AgentRecordType, AgentSessionHandler, SessionError, SessionResult};
use crate::storage::StorageError;
use crate::tool::history::{HistoryHandler, HistoryProvider};
use crate::tool::{ToolError, ToolRegistry};
use crate::types::agent_sessions::history::tool::{HistoryAccess, HistoryAnswer, HistoryQuery};
use crate::types::agent_sessions::history::{
    HistoryPage, HistoryPageRequest, HistoryStore, HistoryStoreDeleted, HistoryStoreParams,
};
use crate::types::agent_sessions::{SessionResource, requests::SessionRequestError, tools::AgentTool};

fn missing(kind: AgentRecordType, id: &str) -> SessionError {
    SessionError::NotFound {
        kind: kind.label(),
        id: id.to_owned(),
    }
}

pub(super) fn enrollment_error(error: StorageError, tools: &[AgentTool]) -> SessionError {
    match error {
        StorageError::NotFound { resource_type, .. }
            if matches!(resource_type.as_str(), "history store" | "memory store") =>
        {
            let (name, index) = if resource_type == "memory store" {
                let index = tools.iter().position(|tool| matches!(tool, AgentTool::Memory(_)));
                ("Memory", index)
            } else {
                let index = tools.iter().position(|tool| matches!(tool, AgentTool::History(_)));
                ("History", index)
            };
            SessionRequestError::invalid(
                format!("{name} store not found in this project."),
                Some(&format!("agent.tools[{}].store_id", index.unwrap_or(0))),
            )
            .into()
        }
        other => other.into(),
    }
}

impl AgentSessionHandler {
    /// Bind model-facing history calls to the same store and admitted session as the API.
    pub(crate) fn bind_history(
        &self,
        registry: &mut ToolRegistry,
        access: &Arc<HistoryAccess>,
    ) -> Result<(), ToolError> {
        registry.attach_history(HistoryHandler::new(Arc::new(self.clone())), access)
    }

    /// # Errors
    /// Returns a validation error or a persistence error.
    pub async fn create_store(
        &self,
        kind: AgentRecordType,
        tenant: &str,
        request: HistoryStoreParams,
    ) -> SessionResult<HistoryStore> {
        request.validate()?;
        let store = request.into_store(kind.id_prefix());
        self.store.create_store(kind, tenant, &store).await?;
        Ok(store)
    }

    /// # Errors
    /// Returns a storage error if the page cannot be read.
    pub async fn list_stores(
        &self,
        kind: AgentRecordType,
        tenant: &str,
        page: &HistoryPageRequest,
    ) -> SessionResult<HistoryPage<HistoryStore>> {
        Ok(self.store.stores(kind, tenant, page).await?)
    }

    /// # Errors
    /// Returns the same missing-resource error for absent and foreign stores.
    pub async fn retrieve_store(&self, kind: AgentRecordType, tenant: &str, id: &str) -> SessionResult<HistoryStore> {
        let store = self.store.store(kind, tenant, id).await?;
        store.ok_or_else(|| missing(kind, id))
    }

    /// # Errors
    /// Returns an error for invalid fields, a missing store or a failed write.
    pub async fn update_store(
        &self,
        kind: AgentRecordType,
        tenant: &str,
        id: &str,
        request: HistoryStoreParams,
    ) -> SessionResult<HistoryStore> {
        request.validate()?;
        self.store
            .update_store(kind, tenant, id, &request)
            .await?
            .ok_or_else(|| missing(kind, id))
    }

    /// # Errors
    /// Returns an error if the store is missing or deletion fails.
    pub async fn delete_store(&self, tenant: &str, id: String) -> SessionResult<HistoryStoreDeleted> {
        if !self.store.delete_history_store(tenant, &id).await? {
            return Err(missing(AgentRecordType::HistoryStore, &id));
        }
        Ok(HistoryStoreDeleted { id, deleted: true })
    }

    /// # Errors
    /// Returns an error if the store is missing or the page cannot be read.
    pub async fn list_members(
        &self,
        tenant: &str,
        id: &str,
        page: &HistoryPageRequest,
    ) -> SessionResult<HistoryPage<SessionResource>> {
        self.retrieve_store(AgentRecordType::HistoryStore, tenant, id).await?;
        Ok(self.store.history_members(tenant, id, page).await?)
    }
}

impl HistoryProvider for AgentSessionHandler {
    fn query_history(
        &self,
        access: Arc<HistoryAccess>,
        query: HistoryQuery,
    ) -> BoxFuture<'_, Result<Option<HistoryAnswer>, ToolError>> {
        Box::pin(async move {
            self.store
                .query_history(&access, &query)
                .await
                .map_err(|_| ToolError::Execution("History is unavailable.".into()))
        })
    }
}
