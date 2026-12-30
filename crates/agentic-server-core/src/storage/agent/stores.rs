//! Store and membership writes share the owning session's transaction.

use super::AgentStore;
use crate::storage::models::agent_session::{self, AgentSession, stores as history_store};
use crate::storage::pool::DbTransaction;
use crate::storage::types::agent_session::AgentRecordType;
use crate::storage::types::history_store::{encode_members, encode_metadata, members};
use crate::storage::{StorageError, StoreResult};
use crate::types::agent_sessions::SessionItem;
use crate::types::agent_sessions::SessionResource;
use crate::types::agent_sessions::history::tool::{
    HistoryAccess, HistoryAnswer, HistoryCursor, HistoryEntry, HistoryHit, HistoryQuery, HistoryRef,
};
use crate::types::agent_sessions::history::{
    Enrollment, HistoryPage, HistoryPageRequest, HistoryStore, HistoryStoreParams,
};
use crate::types::io::{InOutItem, InputItem, OutputItem};
use chrono::{DateTime, SecondsFormat};
use futures::TryStreamExt;
use std::collections::BTreeSet;

impl AgentStore {
    pub(crate) async fn create_store(
        &self,
        kind: AgentRecordType,
        tenant: &str,
        store: &HistoryStore,
    ) -> StoreResult<()> {
        let mut tx = self.pool()?.begin().await?;
        history_store::insert(&mut tx, &AgentSession::try_from((kind, store, tenant))?).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn store(
        &self,
        kind: AgentRecordType,
        tenant: &str,
        id: &str,
    ) -> StoreResult<Option<HistoryStore>> {
        history_store::get(self.pool()?, kind, tenant, id)
            .await?
            .map(TryInto::try_into)
            .transpose()
    }

    pub(crate) async fn update_store(
        &self,
        kind: AgentRecordType,
        tenant: &str,
        id: &str,
        request: &HistoryStoreParams,
    ) -> StoreResult<Option<HistoryStore>> {
        let metadata = encode_metadata(request.metadata.as_ref())?;
        history_store::update(
            self.pool()?,
            kind,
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

    pub(crate) async fn stores(
        &self,
        kind: AgentRecordType,
        tenant: &str,
        page: &HistoryPageRequest,
    ) -> StoreResult<HistoryPage<HistoryStore>> {
        let rows = history_store::list(self.pool()?, kind, tenant, page.before.as_deref(), page.limit.probe()).await?;
        let stores = rows
            .into_iter()
            .map(HistoryStore::try_from)
            .collect::<StoreResult<Vec<_>>>()?;
        Ok(page.finish(kind.cursor_scope(), stores, |store| &store.id))
    }

    pub(crate) async fn history_members(
        &self,
        tenant: &str,
        id: &str,
        request: &HistoryPageRequest,
    ) -> StoreResult<HistoryPage<SessionResource>> {
        let row = history_store::get(self.pool()?, AgentRecordType::HistoryStore, tenant, id)
            .await?
            .ok_or_else(|| StorageError::not_found("history store", id))?;
        let ids = members(&row)?;
        let selected: Vec<_> = ids
            .iter()
            .rev()
            .filter(|id| request.before.as_ref().is_none_or(|before| *id < before))
            .take(request.limit.get() + 1)
            .map(String::as_str)
            .collect();
        let rows = history_store::members(self.pool()?, tenant, &selected).await?;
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
        let row = AgentSession::try_from((AgentRecordType::HistoryStore, store, tenant))?;
        history_store::insert(tx, &row).await?;
    }
    for id in &enrollment.ids {
        let row = history_store::lock(tx, AgentRecordType::HistoryStore, tenant, id)
            .await?
            .ok_or_else(|| StorageError::not_found("history store", id))?;
        let mut ids = members(&row)?;
        if ids.insert(session.into()) {
            history_store::set_members(tx, tenant, id, &encode_members(&ids)?).await?;
        }
    }
    if let Some(store) = &enrollment.created_memory {
        let row = AgentSession::try_from((AgentRecordType::MemoryStore, store, tenant))?;
        history_store::insert(tx, &row).await?;
    }
    if let Some(id) = &enrollment.memory
        && history_store::lock(tx, AgentRecordType::MemoryStore, tenant, id)
            .await?
            .is_none()
    {
        return Err(StorageError::not_found("memory store", id));
    }
    Ok(())
}

/// Delete the memory store that a session created which then could not start.
pub(super) async fn discard_memory(tx: &mut DbTransaction<'_>, tenant: &str, store: &str) -> StoreResult<()> {
    Ok(history_store::discard(tx, AgentRecordType::MemoryStore, tenant, store).await?)
}

pub(super) async fn discard_unused(
    tx: &mut DbTransaction<'_>,
    tenant: &str,
    store: &str,
    session: &str,
) -> StoreResult<()> {
    let kind = AgentRecordType::HistoryStore;
    if let Some(row) = history_store::lock(tx, kind, tenant, store).await? {
        let mut ids = members(&row)?;
        ids.remove(session);
        if ids.is_empty() {
            history_store::discard(tx, kind, tenant, store).await?;
        } else {
            history_store::set_members(tx, tenant, store, &encode_members(&ids)?).await?;
        }
    }
    Ok(())
}

impl AgentStore {
    /// Resolve authorized source sessions once; every tool operation uses the same membership check.
    async fn history_sources(
        &self,
        access: &HistoryAccess,
        source: Option<&str>,
    ) -> StoreResult<Option<BTreeSet<String>>> {
        let pool = self.pool()?;
        if agent_session::get(pool, &access.session, &access.tenant)
            .await?
            .is_none_or(|row| row.deleted != 0)
        {
            return Ok(None);
        }
        let mut sources = BTreeSet::new();
        for id in &access.stores {
            let Some(row) = history_store::get(pool, AgentRecordType::HistoryStore, &access.tenant, id).await? else {
                return Ok(None);
            };
            let ids = members(&row)?;
            if !ids.contains(&access.session) {
                return Ok(None);
            }
            sources.extend(ids);
        }
        if let Some(session) = source {
            if !sources.contains(session)
                || agent_session::get(pool, session, &access.tenant)
                    .await?
                    .is_none_or(|row| row.deleted != 0)
            {
                return Ok(None);
            }
            sources.retain(|id| id == session);
        }
        Ok(Some(sources))
    }

    pub(crate) async fn query_history(
        &self,
        access: &HistoryAccess,
        query: &HistoryQuery,
    ) -> StoreResult<Option<HistoryAnswer>> {
        let pool = self.pool()?;
        let Some(sources) = self.history_sources(access, query.session()).await? else {
            return Ok(None);
        };
        let (limit, cursor) = query.page();
        let cursor = match cursor {
            Some(value) => match HistoryCursor::decode(value) {
                Some(cursor) if sources.contains(&cursor.session_id) => Some(cursor),
                _ => return Ok(query.empty()),
            },
            None => None,
        };
        let mut hits = Vec::new();
        let mut entries = Vec::new();
        let mut last = None;
        let mut has_more = false;
        'sessions: for session in &sources {
            let mut rows = history_store::messages(pool, &access.tenant, session);
            while let Some(row) = rows.try_next().await? {
                let seq = row
                    .seq
                    .ok_or_else(|| StorageError::Validation("missing history sequence".into()))?;
                if cursor
                    .as_ref()
                    .is_some_and(|cursor| (session.as_str(), seq) <= (cursor.session_id.as_str(), cursor.seq))
                {
                    continue;
                }
                let item = SessionItem::try_from(&row)?;
                let Some(text) = item.history_text() else { continue };
                let reference = HistoryRef {
                    session: session.clone(),
                    turn: item.turn_id,
                    item: row.public_id,
                };
                let created_at = DateTime::from_timestamp(row.created_at, 0)
                    .ok_or_else(|| StorageError::Validation("invalid history timestamp".into()))?
                    .to_rfc3339_opts(SecondsFormat::Secs, true);
                if let HistoryQuery::Read(read) = query {
                    if reference != read.r#ref {
                        continue;
                    }
                    return Ok(Some(read.answer(reference, &text, created_at)));
                }
                if let HistoryQuery::Search(search) = query
                    && !text.to_lowercase().contains(&search.query.to_lowercase())
                {
                    continue;
                }
                if hits.len() + entries.len() == limit {
                    has_more = true;
                    break 'sessions;
                }
                let hit = HistoryHit {
                    r#ref: reference,
                    snippet: text.chars().take(300).collect(),
                    created_at,
                };
                match query {
                    HistoryQuery::Search(_) => hits.push(hit),
                    HistoryQuery::List(_) => {
                        let role = match &item.data {
                            InOutItem::Input(InputItem::Message(message)) => message.role.as_str().to_owned(),
                            InOutItem::Output(OutputItem::Message(message)) => message.role.clone(),
                            _ => continue,
                        };
                        entries.push(HistoryEntry {
                            hit,
                            r#type: "message",
                            role,
                        });
                    }
                    HistoryQuery::Read(_) => unreachable!(),
                }
                last = Some(HistoryCursor {
                    session_id: session.clone(),
                    seq,
                });
            }
        }
        let next_cursor = last.filter(|_| has_more).map(|cursor| cursor.encode()).transpose()?;
        Ok(match query {
            HistoryQuery::Search(_) => Some(HistoryAnswer::Hits {
                hits,
                partial: false,
                next_cursor,
            }),
            HistoryQuery::List(_) => Some(HistoryAnswer::Items {
                items: entries,
                next_cursor,
            }),
            HistoryQuery::Read(_) => None,
        })
    }
}
