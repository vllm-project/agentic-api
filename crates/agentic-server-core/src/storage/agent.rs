//! Typed persistence for managed sessions. Only the session mode calls this store.

mod history;
mod stores;

use super::models::history_store;
use crate::types::agent_sessions::history::Enrollment;

use super::models::agent_session_request::{self, RequestAdmission, TurnCompletion};
use super::models::background::Claim;
use super::types::agent_session::{Admission, PendingSessionRequest};
use crate::types::agent_sessions::events::CreateSessionEvents;
use crate::utils::common::uuid7_str;

use std::collections::HashMap;
use std::sync::Arc;

use super::StorageError;
use super::models::agent_session::{self, AgentSession, AgentSessionTurn};
use super::models::item;
use super::types::agent_session::SessionItemRecord;
use super::types::item::{ItemKind, ItemMetadata, SessionItemMetadata, encode};
use super::{DbPool, StoreResult};
use crate::types::agent_sessions::events::SessionInputEvent;
use crate::types::agent_sessions::{SessionItem, SessionResource, SessionStatus, SessionTurn, TurnError, TurnStatus};
use crate::types::io::InOutItem;
use crate::utils::common::utcnow_str;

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
        for mut row in item::create_in_tx(&mut tx, items, None).await? {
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
            history_store::discard_unused(&mut tx, tenant, &store.id).await?;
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
            history_store::detach(&mut tx, tenant, &session.id).await?;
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
    pub(crate) async fn admit(
        &self,
        tenant: &str,
        revision: i64,
        session: &SessionResource,
        turn: Option<&SessionTurn>,
        key: &str,
        input: &CreateSessionEvents,
    ) -> StoreResult<Admission> {
        let turn = turn.map(AgentSessionTurn::try_from).transpose()?;
        let events = input
            .events
            .iter()
            .filter(|event| !matches!(event, SessionInputEvent::Cancel))
            .cloned()
            .collect();
        let queued = CreateSessionEvents { events };
        let payload = (!queued.events.is_empty() && session.status != SessionStatus::Idle)
            .then(|| String::try_from(&queued))
            .transpose()?;
        Ok(agent_session_request::admit(
            self.pool()?,
            RequestAdmission {
                id: &uuid7_str("input_"),
                state: &AgentSession::try_from((session, tenant, revision))?,
                key,
                payload: payload.as_deref(),
                cancel: session.status != SessionStatus::Idle
                    && input
                        .events
                        .iter()
                        .any(|event| matches!(event, SessionInputEvent::Cancel)),
                limited: payload.is_some()
                    && input
                        .events
                        .iter()
                        .any(|event| matches!(event, SessionInputEvent::Message { .. })),
                turn: turn.as_ref(),
                claim: self.claim(),
            },
        )
        .await?)
    }

    pub(crate) async fn pending(&self, session: &str) -> StoreResult<Vec<PendingSessionRequest>> {
        agent_session_request::pending(self.pool()?, session)
            .await?
            .into_iter()
            .map(TryInto::try_into)
            .collect()
    }

    pub(crate) async fn has_queued_input(&self, session: &str) -> StoreResult<bool> {
        Ok(agent_session_request::has_queued_input(self.pool()?, session).await?)
    }

    pub(crate) async fn held(&self, session: &str) -> StoreResult<Vec<PendingSessionRequest>> {
        agent_session_request::held(self.pool()?, session)
            .await?
            .into_iter()
            .map(TryInto::try_into)
            .collect()
    }

    pub(crate) async fn cancel_requested(&self, session: &str, turn: &str) -> StoreResult<bool> {
        Ok(agent_session_request::cancel_requested(self.pool()?, session, turn).await?)
    }

    pub(crate) async fn finish(
        &self,
        tenant: &str,
        revision: i64,
        session: &SessionResource,
        turn: &SessionTurn,
        require_empty: bool,
    ) -> StoreResult<bool> {
        let mut tx = self.pool()?.begin().await?;
        if !agent_session_request::finish_in_tx(
            &mut tx,
            TurnCompletion {
                state: &AgentSession::try_from((session, tenant, revision))?,
                turn: &AgentSessionTurn::try_from(turn)?,
                require_empty,
                owner: &self.owner,
            },
        )
        .await?
        {
            return Ok(false);
        }
        // Admission holds this same parent lock. Retire results addressed to the terminal
        // turn, preserving queued messages and the request keys used for idempotency.
        if !require_empty {
            for row in agent_session_request::pending(&mut *tx, &session.id).await? {
                let mut pending = PendingSessionRequest::try_from(row)?;
                let before = pending.input.events.len();
                pending.input.events.retain(
                    |event| !matches!(event, SessionInputEvent::ToolResult { turn_id, .. } if turn_id == &turn.id),
                );
                if pending.input.events.len() != before {
                    let payload = (!pending.input.events.is_empty())
                        .then(|| String::try_from(&pending.input))
                        .transpose()?;
                    agent_session_request::set_payload_in_tx(&mut tx, &pending.id, payload.as_deref()).await?;
                }
            }
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(crate) async fn admitted(&self, session: &str, key: &str) -> StoreResult<bool> {
        Ok(agent_session_request::admitted(self.pool()?, session, key).await?)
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
        let answered = SessionItem::answered_calls(items.iter().map(|item| &item.data));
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
        agent_session::write_turn_in_tx(&mut tx, &AgentSessionTurn::try_from(&turn)?).await?;
        agent_session::update_in_tx(&mut tx, &AgentSession::try_from((&session, tenant, revision))?).await?;
        agent_session::finish_interrupted_in_tx(&mut tx, id, &turn.id).await?;
        tx.commit().await?;
        Ok(true)
    }
}
