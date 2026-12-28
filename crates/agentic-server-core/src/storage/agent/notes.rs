//! Notes of memory stores. The mode has checked that the store belongs to the tenant.

use super::AgentStore;
use crate::storage::StoreResult;
use crate::storage::models::agent_session::notes;
use crate::storage::models::item::Item;
use crate::storage::types::memory_note::encode_content;
use crate::types::agent_sessions::memory::MemoryNote;
use crate::utils::common::utcnow_str;

fn row(tenant: &str, store: &str, id: String, content: &str) -> StoreResult<Item> {
    let now = utcnow_str();
    let (data, metadata) = encode_content(content, now)?;
    Ok(Item {
        public_id: id.clone(),
        id,
        data,
        metadata,
        created_at: now,
        tenant_id: Some(tenant.into()),
        session_id: Some(store.into()),
        ..Item::default()
    })
}

impl AgentStore {
    /// Creates the note at `path`, or returns `None` if the store has one there.
    pub(crate) async fn create_note(
        &self,
        tenant: &str,
        store: &str,
        path: &str,
        content: &str,
    ) -> StoreResult<Option<MemoryNote>> {
        let mut row = row(tenant, store, MemoryNote::id_at(store, path), content)?;
        row.note_path = Some(path.into());
        let created = notes::create(self.pool()?, &row).await?;
        created.map(TryInto::try_into).transpose()
    }

    pub(crate) async fn note(&self, tenant: &str, store: &str, id: &str) -> StoreResult<Option<MemoryNote>> {
        let row = notes::get(self.pool()?, tenant, store, id).await?;
        row.filter(|row| row.note_path.is_some())
            .map(TryInto::try_into)
            .transpose()
    }

    /// Whether the store has the note or had it. The ID of a deleted note still works as a page cursor.
    pub(crate) async fn knows_note(&self, tenant: &str, store: &str, id: &str) -> StoreResult<bool> {
        Ok(notes::get(self.pool()?, tenant, store, id).await?.is_some())
    }

    /// Up to `limit` notes in the order of their IDs, from the one after `after` on.
    pub(crate) async fn notes(
        &self,
        tenant: &str,
        store: &str,
        after: &str,
        limit: i64,
    ) -> StoreResult<Vec<MemoryNote>> {
        let rows = notes::list(self.pool()?, tenant, store, after, limit).await?;
        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// Replaces the content if the note is live and still has the `expected` revision.
    pub(crate) async fn update_note(
        &self,
        tenant: &str,
        store: &str,
        id: &str,
        expected: i64,
        content: &str,
    ) -> StoreResult<Option<MemoryNote>> {
        let row = row(tenant, store, id.into(), content)?;
        let updated = notes::update(self.pool()?, &row, expected).await?;
        updated.map(TryInto::try_into).transpose()
    }

    /// Deletes the note if it is live and still has the `expected` revision.
    pub(crate) async fn delete_note(&self, tenant: &str, store: &str, id: &str, expected: i64) -> StoreResult<bool> {
        Ok(notes::delete(self.pool()?, tenant, store, id, expected).await?)
    }
}
