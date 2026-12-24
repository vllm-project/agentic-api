//! Store and membership writes share the owning session's transaction.

use super::AgentStore;
use crate::storage::models::history_store::{self, StoreRow};
use crate::storage::pool::DbTransaction;
use crate::storage::types::history_store::encode_metadata;
use crate::storage::{StorageError, StoreResult};
use crate::types::agent_sessions::SessionItem;
use crate::types::agent_sessions::SessionResource;
use crate::types::agent_sessions::history::tool::{HistoryAccess, HistoryAnswer, HistoryHit, HistoryQuery, HistoryRef};
use crate::types::agent_sessions::history::{
    Enrollment, HistoryPage, HistoryPageRequest, HistoryStore, HistoryStoreParams,
};
use futures::TryStreamExt;

impl AgentStore {
    pub(crate) async fn create_history_store(&self, tenant: &str, store: &HistoryStore) -> StoreResult<()> {
        let mut tx = self.pool()?.begin().await?;
        history_store::insert(&mut tx, tenant, &StoreRow::try_from(store)?).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn history_store(&self, tenant: &str, id: &str) -> StoreResult<Option<HistoryStore>> {
        history_store::get(self.pool()?, tenant, id)
            .await?
            .map(TryInto::try_into)
            .transpose()
    }

    pub(crate) async fn update_history_store(
        &self,
        tenant: &str,
        id: &str,
        request: &HistoryStoreParams,
    ) -> StoreResult<Option<HistoryStore>> {
        let metadata = encode_metadata(request.metadata.as_ref())?;
        history_store::update(
            self.pool()?,
            tenant,
            id,
            request.name.as_ref().map(String::as_str),
            metadata.as_deref(),
        )
        .await?
        .map(TryInto::try_into)
        .transpose()
    }

    pub(crate) async fn delete_history_store(&self, tenant: &str, id: &str) -> StoreResult<bool> {
        Ok(history_store::delete(self.pool()?, tenant, id).await?)
    }

    pub(crate) async fn history_stores(
        &self,
        tenant: &str,
        page: &HistoryPageRequest,
    ) -> StoreResult<HistoryPage<HistoryStore>> {
        let rows = history_store::list(self.pool()?, tenant, page.before.as_deref(), page.limit.probe()).await?;
        let stores = rows
            .into_iter()
            .map(HistoryStore::try_from)
            .collect::<StoreResult<Vec<_>>>()?;
        Ok(page.finish("stores", stores, |store| &store.id))
    }

    pub(crate) async fn history_members(
        &self,
        tenant: &str,
        id: &str,
        request: &HistoryPageRequest,
    ) -> StoreResult<HistoryPage<SessionResource>> {
        let rows = history_store::members(
            self.pool()?,
            tenant,
            id,
            request.before.as_deref(),
            request.limit.probe(),
        )
        .await?;
        // Advance past scanned candidates, including tombstones. An empty page can have a successor.
        let candidates = request.finish(id, rows, |row| &row.id);
        let data = candidates
            .data
            .into_iter()
            .filter(|row| row.deleted == 0)
            .map(SessionResource::try_from)
            .collect::<StoreResult<Vec<_>>>()?;
        Ok(HistoryPage {
            object: candidates.object,
            data,
            next: candidates.next,
            has_more: candidates.has_more,
        })
    }
}

pub(super) async fn enroll(
    tx: &mut DbTransaction<'_>,
    tenant: &str,
    session: &str,
    enrollment: &Enrollment,
) -> StoreResult<()> {
    for store in &enrollment.created {
        history_store::insert(tx, tenant, &StoreRow::try_from(store)?).await?;
    }
    for id in &enrollment.ids {
        if !history_store::enroll(tx, tenant, session, id).await? {
            return Err(StorageError::not_found("history store", id));
        }
    }
    Ok(())
}

impl AgentStore {
    pub(crate) async fn query_history(
        &self,
        access: &HistoryAccess,
        query: &HistoryQuery,
    ) -> StoreResult<Option<HistoryAnswer>> {
        let mut hits = Vec::new();
        for store in &access.stores {
            let mut rows = history_store::messages(
                self.pool()?,
                &access.tenant,
                &access.session,
                store,
                query.session_id.as_deref(),
                query.item_id.as_deref(),
            );
            while let Some(row) = rows.try_next().await? {
                let item = SessionItem::try_from(&row)?;
                let Some(text) = item.history_text() else { continue };
                let reference = HistoryRef {
                    session_id: row
                        .session_id
                        .ok_or_else(|| StorageError::Validation("missing session owner".into()))?,
                    item_id: row.public_id,
                };
                if query.item_id.is_some() {
                    return Ok(Some(HistoryAnswer::Message {
                        r#ref: reference,
                        item: Box::new(item),
                    }));
                }
                if query
                    .search
                    .as_ref()
                    .is_some_and(|term| !text.to_lowercase().contains(term))
                    || hits.iter().any(|hit: &HistoryHit| hit.r#ref == reference)
                {
                    continue;
                }
                hits.push(HistoryHit {
                    r#ref: reference,
                    snippet: text.chars().take(300).collect(),
                });
                if hits.len() == query.limit.get() {
                    return Ok(Some(HistoryAnswer::Hits { hits }));
                }
            }
        }
        Ok(query.item_id.is_none().then_some(HistoryAnswer::Hits { hits }))
    }
}
