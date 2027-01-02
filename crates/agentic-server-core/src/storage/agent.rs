//! Typed persistence for Agents sessions and history stores. Only the Agents mode calls this store.

mod history;
mod input;
mod notes;
mod stores;

use crate::types::agent_sessions::history::Enrollment;

use super::models::background::Claim;
use crate::types::agent_sessions::SessionSubagent;
use crate::utils::common::uuid7_str;

use indexmap::IndexMap;
use std::collections::HashMap;
use std::sync::Arc;

use super::StorageError;
use super::models::agent_session::{self, AgentSession, AgentSessionTurn};
use super::models::item;
use super::types::agent_session::SessionItemRecord;
use super::types::item::{ItemKind, ItemMetadata, SessionItemMetadata, encode};
use super::{DbPool, StoreResult};
use crate::types::agent_sessions::{SessionItem, SessionResource, SessionStatus, SessionTurn, TurnError, TurnStatus};
use crate::types::io::InOutItem;
use crate::utils::common::utcnow_str;

/// Agents storage service, sharing the item store for session history and rehydration.
#[derive(Clone, Debug)]
pub struct AgentStore {
    pool: Option<Arc<DbPool>>,
    owner: Arc<str>,
}

impl AgentStore {
    /// Creates a disabled agent store.
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            pool: None,
            owner: "".into(),
        }
    }

    fn pool(&self) -> StoreResult<&DbPool> {
        self.pool.as_deref().ok_or(StorageError::NotConfigured)
    }

    #[must_use]
    pub fn new(pool: Arc<DbPool>) -> Self {
        Self {
            pool: Some(pool),
            owner: uuid7_str("session_owner_").into(),
        }
    }

    fn claim(&self) -> Claim<'_> {
        Claim {
            owner: &self.owner,
            lease_expires_at: chrono::Utc::now().timestamp_millis() + 30_000,
        }
    }

    pub(crate) async fn create(
        &self,
        tenant: &str,
        session: &SessionResource,
        turn: &SessionTurn,
        context: &[InOutItem],
        enrollment: &Enrollment,
    ) -> StoreResult<()> {
        let row = AgentSession::try_from((session, tenant, 0))?;
        let turn = AgentSessionTurn::try_from(turn)?;
        let items = context.iter().map(encode).collect::<StoreResult<Vec<_>>>()?;
        let mut tx = self.pool()?.begin().await?;
        agent_session::create_in_tx(&mut tx, &row).await?;
        stores::enroll(&mut tx, tenant, &session.id, enrollment).await?;
        agent_session::write_turn_in_tx(&mut tx, &turn).await?;
        agent_session::claim_in_tx(&mut tx, &turn.session_id, self.claim()).await?;
        for mut row in item::create_in_tx(&mut tx, items, None, tenant).await? {
            row.session_id = Some(turn.session_id.clone());
            row.turn_id = Some(turn.id.clone());
            row.agent_id = Some(turn.agent_id.clone());
            row.tenant_id = Some(tenant.into());
            row.session_visibility = Some("context".into());
            item::attach_session_in_tx(&mut tx, &row).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn discard(&self, tenant: &str, id: &str, enrollment: &Enrollment) -> StoreResult<()> {
        let mut tx = self.pool()?.begin().await?;
        agent_session::discard_in_tx(&mut tx, id, tenant).await?;
        for store in &enrollment.created {
            stores::discard_unused(&mut tx, tenant, &store.id, id).await?;
        }
        if let Some(store) = &enrollment.created_memory {
            stores::discard_memory(&mut tx, tenant, &store.id).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn get(&self, tenant: &str, id: &str) -> StoreResult<Option<(SessionResource, i64, bool)>> {
        agent_session::get(self.pool()?, id, tenant)
            .await?
            .map(|row| {
                let revision = row.revision;
                let deleted = row.deleted != 0;
                Ok((row.try_into()?, revision, deleted))
            })
            .transpose()
    }

    pub(crate) async fn list(&self, tenant: &str) -> StoreResult<Vec<SessionResource>> {
        agent_session::list(self.pool()?, tenant)
            .await?
            .into_iter()
            .map(TryInto::try_into)
            .collect()
    }

    pub(crate) async fn update(
        &self,
        tenant: &str,
        revision: i64,
        session: &SessionResource,
        enrollment: Option<&Enrollment>,
    ) -> StoreResult<bool> {
        let row = AgentSession::try_from((session, tenant, revision))?;
        let mut tx = self.pool()?.begin().await?;
        let updated = agent_session::update_in_tx(&mut tx, &row).await?;
        if updated && let Some(enrollment) = enrollment {
            stores::enroll(&mut tx, tenant, &session.id, enrollment).await?;
        }
        tx.commit().await?;
        Ok(updated)
    }

    pub(crate) async fn delete(&self, tenant: &str, id: &str) -> StoreResult<bool> {
        Ok(agent_session::delete(self.pool()?, id, tenant).await?)
    }

    pub(crate) async fn write_turn(&self, turn: &SessionTurn) -> StoreResult<()> {
        let row = AgentSessionTurn::try_from(turn)?;
        let mut tx = self.pool()?.begin().await?;
        agent_session::hold_execution_in_tx(&mut tx, &row.session_id, &row.id, &self.owner).await?;
        agent_session::write_turn_in_tx(&mut tx, &row).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn turns(&self, session: &str) -> StoreResult<Vec<SessionTurn>> {
        agent_session::turns(self.pool()?, session)
            .await?
            .into_iter()
            .map(TryInto::try_into)
            .collect()
    }

    pub(crate) async fn turn(&self, session: &str, turn: &str) -> StoreResult<Option<SessionTurn>> {
        agent_session::turn(self.pool()?, session, turn)
            .await?
            .map(TryInto::try_into)
            .transpose()
    }

    pub(crate) async fn subagents(&self, session: &str) -> StoreResult<Vec<SessionSubagent>> {
        let mut agents = IndexMap::<String, SessionSubagent>::new();
        for row in agent_session::subagents(self.pool()?, session).await? {
            let id = row
                .subagent_id
                .as_ref()
                .ok_or_else(|| StorageError::Validation("child turn has no subagent".into()))?
                .clone();
            if let Some(details) = &row.subagent_details {
                agents.insert(id.clone(), SessionSubagent::try_from(details.as_str())?);
            }
            if let Some(usage) = SessionTurn::try_from(row)?.usage
                && let Some(agent) = agents.get_mut(&id)
            {
                agent.usage = Some(agent.usage.unwrap_or_default().saturating_add(usage));
            }
        }
        Ok(agents.into_values().collect())
    }

    pub(crate) async fn has_subagent(&self, session: &str, subagent: &str) -> StoreResult<bool> {
        Ok(agent_session::has_subagent(self.pool()?, session, subagent).await?)
    }

    pub(crate) async fn active_subagents(&self, session: &str) -> StoreResult<Vec<SessionTurn>> {
        agent_session::active_subagents(self.pool()?, session)
            .await?
            .into_iter()
            .map(TryInto::try_into)
            .collect()
    }

    pub(crate) async fn subagent_items(
        &self,
        session: &str,
        subagent: &str,
        turn: Option<&str>,
    ) -> StoreResult<Vec<SessionItem>> {
        item::subagent_items(self.pool()?, session, subagent, turn)
            .await?
            .iter()
            .map(SessionItem::try_from)
            .collect()
    }

    pub(crate) async fn items(&self, session: &str, include_pending: bool) -> StoreResult<Vec<SessionItemRecord>> {
        let mut indexes = HashMap::<String, u32>::new();
        let mut items = Vec::new();
        for row in item::session_items(self.pool()?, session, include_pending).await? {
            let metadata = ItemMetadata::try_from(row.metadata.as_str())?;
            let turn_id = row
                .turn_id
                .as_deref()
                .ok_or_else(|| StorageError::Validation("session item has no turn".into()))?;
            let output_index = if metadata.kind == ItemKind::Output {
                let next = indexes.entry(turn_id.to_owned()).or_default();
                let index = *next;
                *next = next
                    .checked_add(1)
                    .ok_or_else(|| StorageError::Validation("too many turn outputs".into()))?;
                Some(index)
            } else {
                None
            };
            let item = SessionItem::try_from(&row)?;
            items.push(SessionItemRecord {
                id: row.id,
                output_index,
                item,
            });
        }
        Ok(items)
    }

    pub(crate) async fn mark_failed(&self, id: &str, error: Option<&str>) -> StoreResult<()> {
        let row = item::get_items(self.pool()?, &[id.into()])
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| StorageError::not_found("Item", id))?;
        let (Some(session), Some(turn)) = (row.session_id.as_deref(), row.turn_id.as_deref()) else {
            return Err(StorageError::Validation("session item has no owner".into()));
        };
        let mut metadata = SessionItemMetadata::try_from(row.metadata.as_str())?;
        metadata.failed = true;
        metadata.tool_error = error.map(str::to_owned);
        let mut tx = self.pool()?.begin().await?;
        agent_session::hold_execution_in_tx(&mut tx, session, turn, &self.owner).await?;
        item::set_metadata_in_tx(&mut tx, id, &String::try_from(&metadata)?).await?;
        tx.commit().await?;
        Ok(())
    }
}

impl AgentStore {
    pub(crate) async fn renew(&self, session: &str) -> StoreResult<bool> {
        Ok(agent_session::renew(self.pool()?, session, self.claim()).await?)
    }

    pub(crate) async fn release(&self, session: &str) -> StoreResult<()> {
        Ok(agent_session::release(self.pool()?, session, &self.owner).await?)
    }

    pub(crate) async fn needs_resume(&self, tenant: &str, session: &str) -> StoreResult<bool> {
        Ok(agent_session::needs_resume(self.pool()?, tenant, session).await?)
    }

    pub(crate) async fn update_execution(
        &self,
        tenant: &str,
        revision: i64,
        session: &SessionResource,
        turn: &SessionTurn,
    ) -> StoreResult<bool> {
        let mut tx = self.pool()?.begin().await?;
        agent_session::hold_execution_in_tx(&mut tx, &session.id, &turn.id, &self.owner).await?;
        let updated =
            agent_session::update_in_tx(&mut tx, &AgentSession::try_from((session, tenant, revision))?).await?;
        tx.commit().await?;
        Ok(updated)
    }

    pub(crate) async fn recover(&self) -> StoreResult<usize> {
        let mut recovered = 0;
        let mut after = String::new();
        loop {
            let candidates = agent_session::recoverable(self.pool()?, &after).await?;
            if candidates.is_empty() {
                return Ok(recovered);
            }
            for (tenant, id) in candidates {
                recovered += usize::from(self.recover_session(&tenant, &id).await?);
                // Waiting calls remain recoverable until their client supplies a result.
                after = id;
            }
        }
    }

    pub(crate) async fn recover_session(&self, tenant: &str, id: &str) -> StoreResult<bool> {
        let mut tx = self.pool()?.begin().await?;
        let Some(row) = agent_session::lock_interrupted_in_tx(&mut tx, tenant, id).await? else {
            return Ok(false);
        };
        let revision = row.revision;
        let mut session = SessionResource::try_from(row)?;
        let mut turn = SessionTurn::try_from(agent_session::active_turn_in_tx(&mut tx, id).await?)?;
        let rows = item::session_turn_items_in_tx(&mut tx, id, &turn.id).await?;
        let items = rows
            .iter()
            .map(SessionItem::try_from)
            .collect::<StoreResult<Vec<_>>>()?;
        let answered = SessionItem::answered_calls(&items);
        for (row, item) in rows.iter().zip(&items) {
            if !item.failed && item.is_unanswered_call(&answered) {
                let mut metadata = SessionItemMetadata::try_from(row.metadata.as_str())?;
                metadata.failed = true;
                item::set_metadata_in_tx(&mut tx, &row.id, &String::try_from(&metadata)?).await?;
            }
        }
        turn.status = TurnStatus::Failed;
        turn.completed_at = Some(utcnow_str());
        turn.error = Some(TurnError {
            code: "internal_error".into(),
            message: "Session execution was interrupted.".into(),
        });
        session.status = SessionStatus::Idle;
        session.required_actions.clear();
        session.last_active_at = utcnow_str();
        if let Some(usage) = turn.usage {
            session.usage = Some(session.usage.unwrap_or_default().saturating_add(usage));
        }
        let row = AgentSessionTurn::try_from(&turn)?;
        agent_session::write_turn_in_tx(&mut tx, &row).await?;
        // Interrupted root output is published below; its unfinished subagents' output matches it.
        agent_session::close_subagents_in_tx(&mut tx, &row, false).await?;
        agent_session::update_in_tx(&mut tx, &AgentSession::try_from((&session, tenant, revision))?).await?;
        agent_session::finish_interrupted_in_tx(&mut tx, id, &turn.id).await?;
        tx.commit().await?;
        Ok(true)
    }
}
