//! Memory-store management. The stores belong to the tenant, not to a session.

use super::{AgentSessionHandler, SessionError, SessionResult};
use crate::types::agent_sessions::stores::{StorePage, StoreParams, StoreResource};
use crate::utils::common::{utcnow_str, uuid7_str};

const ID_PREFIX: &str = "memstore_";

impl AgentSessionHandler {
    /// # Errors
    /// Returns an error for invalid fields, or if storage fails.
    pub async fn create_memory_store(&self, tenant: &str, params: StoreParams) -> SessionResult<StoreResource> {
        let changes = params.into_changes()?;
        let store = StoreResource {
            id: uuid7_str(ID_PREFIX),
            created_at: utcnow_str(),
            name: changes.name,
            metadata: changes.metadata,
        };
        self.store.create_memory_store(tenant, &store).await?;
        Ok(store)
    }

    /// # Errors
    /// Returns an error if the tenant has no such store, or if storage fails.
    pub async fn memory_store(&self, tenant: &str, id: &str) -> SessionResult<StoreResource> {
        let store = self.store.memory_store(tenant, id).await?;
        store.ok_or(SessionError::MemoryStoreNotFound)
    }

    /// The page of up to `limit` stores that the cursor `page` continues with, or the first one.
    ///
    /// # Errors
    /// Returns an error for a cursor that is not from this list, or if storage fails.
    pub async fn memory_stores(&self, tenant: &str, page: Option<&str>, limit: usize) -> SessionResult<StorePage> {
        let after = page.map(|page| StorePage::cursor(page, ID_PREFIX)).transpose()?;
        let fetched = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let after = after.as_deref().unwrap_or_default();
        Ok(StorePage::new(
            self.store.memory_stores(tenant, after, fetched).await?,
            limit,
        ))
    }

    /// Sets the fields `params` sends and leaves the others as they are.
    ///
    /// # Errors
    /// Returns an error for invalid fields or an unknown store, or if storage fails.
    pub async fn update_memory_store(
        &self,
        tenant: &str,
        id: &str,
        params: StoreParams,
    ) -> SessionResult<StoreResource> {
        let changes = params.into_changes()?;
        if !self.store.update_memory_store(tenant, id, &changes).await? {
            return Err(SessionError::MemoryStoreNotFound);
        }
        self.memory_store(tenant, id).await
    }
}
