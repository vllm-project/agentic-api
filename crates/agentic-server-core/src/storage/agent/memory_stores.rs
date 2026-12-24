//! Memory stores of a tenant.

use super::super::models::agent_memory_store::{self, AgentMemoryStore};
use super::super::types::agent_memory_store::encode_metadata;
use super::{AgentStore, StoreResult};
use crate::types::agent_sessions::stores::{StoreChanges, StoreResource};

impl AgentStore {
    pub(crate) async fn create_memory_store(&self, tenant: &str, store: &StoreResource) -> StoreResult<()> {
        let row = AgentMemoryStore::try_from((store, tenant))?;
        Ok(agent_memory_store::create(self.pool()?, &row).await?)
    }

    pub(crate) async fn memory_store(&self, tenant: &str, id: &str) -> StoreResult<Option<StoreResource>> {
        let row = agent_memory_store::get(self.pool()?, id, tenant).await?;
        row.map(TryInto::try_into).transpose()
    }

    /// Up to `limit` stores created after the store `after`, oldest first.
    pub(crate) async fn memory_stores(&self, tenant: &str, after: &str, limit: i64) -> StoreResult<Vec<StoreResource>> {
        let rows = agent_memory_store::list(self.pool()?, tenant, after, limit).await?;
        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// Applies `changes`, and says whether the tenant has the store.
    pub(crate) async fn update_memory_store(
        &self,
        tenant: &str,
        id: &str,
        changes: &StoreChanges,
    ) -> StoreResult<bool> {
        let metadata = encode_metadata(changes.metadata.as_ref())?;
        let (name, metadata) = (changes.name.as_deref(), metadata.as_deref());
        Ok(agent_memory_store::update(self.pool()?, id, tenant, name, metadata).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::create_pool_with_schema;
    use crate::types::conversations::ConversationMetadata;
    use crate::utils::common::uuid7_str;

    async fn check_stores(url: &str) {
        let agents = AgentStore::new(create_pool_with_schema(Some(url)).await.unwrap());
        let (owner, other) = (uuid7_str("tenant_"), uuid7_str("tenant_"));
        let mut ids = Vec::new();
        for created_at in 1..=3 {
            let store = StoreResource {
                id: uuid7_str("memstore_"),
                created_at,
                name: None,
                metadata: None,
            };
            agents.create_memory_store(&owner, &store).await.unwrap();
            ids.push(store.id);
        }
        let list = |tenant: &str, after: &str, limit| {
            let (agents, tenant, after) = (agents.clone(), tenant.to_owned(), after.to_owned());
            async move {
                let stores = agents.memory_stores(&tenant, &after, limit).await.unwrap();
                stores.into_iter().map(|store| store.id).collect::<Vec<_>>()
            }
        };
        assert_eq!(list(&owner, "", 2).await, ids[..2]);
        assert_eq!(list(&owner, &ids[1], 2).await, ids[2..]);

        // Two requests that set different fields at the same time both last.
        let renamed = StoreChanges {
            name: Some("House style".into()),
            metadata: None,
        };
        let metadata = ConversationMetadata::from([("team".to_owned(), "support".to_owned())]);
        let tagged = StoreChanges {
            name: None,
            metadata: Some(metadata.clone()),
        };
        let (first, second) = tokio::join!(
            agents.update_memory_store(&owner, &ids[0], &renamed),
            agents.update_memory_store(&owner, &ids[0], &tagged)
        );
        assert!(first.unwrap() && second.unwrap());
        let stored = agents.memory_store(&owner, &ids[0]).await.unwrap().unwrap();
        assert_eq!(
            (stored.name.as_deref(), stored.metadata),
            (Some("House style"), Some(metadata))
        );

        assert!(agents.memory_store(&other, &ids[0]).await.unwrap().is_none());
        assert!(!agents.update_memory_store(&other, &ids[0], &renamed).await.unwrap());
        assert!(list(&other, "", 10).await.is_empty());
    }

    #[tokio::test]
    async fn stores_page_update_and_stay_with_their_tenant() {
        check_stores("sqlite::memory:").await;
    }

    #[tokio::test]
    #[ignore = "requires TEST_POSTGRES_URL pointing to an isolated PostgreSQL database"]
    async fn postgres_stores_page_update_and_stay_with_their_tenant() {
        check_stores(&std::env::var("TEST_POSTGRES_URL").unwrap()).await;
    }
}
