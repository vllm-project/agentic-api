//! Admission writes client-facing input once into items. Applying it assigns its turn sequence and publishes it.

use std::collections::BTreeSet;

use super::AgentStore;
use crate::storage::models::agent_session::{self, AgentSession, AgentSessionTurn, input};
use crate::storage::models::item;
use crate::storage::pool::DbTransaction;
use crate::storage::types::agent_input::{accepted_items, encode_keys, keys};
use crate::storage::types::agent_session::encode_required_actions;
use crate::storage::types::agent_session::{Admission, SessionItemRecord};
use crate::storage::types::item::encode_session;
use crate::storage::{StorageError, StoreResult};
use crate::types::agent_sessions::events::{CreateSessionEvents, SessionInputEvent};
use crate::types::agent_sessions::{RequiredAction, SessionItem, SessionResource, SessionStatus, SessionTurn};
use crate::types::io::{InOutItem, InputItem};
use crate::utils::common::uuid7_str;

impl AgentStore {
    pub(crate) async fn admitted(&self, session: &str, key: &str) -> StoreResult<bool> {
        for encoded in input::request_keys(self.pool()?, session).await? {
            if keys(&encoded)?.contains(key) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) async fn admit(
        &self,
        tenant: &str,
        revision: i64,
        session: &SessionResource,
        turn: Option<&SessionTurn>,
        key: &str,
        events: &CreateSessionEvents,
    ) -> StoreResult<Admission> {
        let mut tx = self.pool()?.begin().await?;
        let Some(row) = input::lock(&mut tx, tenant, &session.id).await? else {
            return Ok(Admission::Retry);
        };
        let resumed = agent_session::claim_waiting_in_tx(&mut tx, &session.id, self.claim()).await?;
        for encoded in input::request_keys(&mut *tx, &session.id).await? {
            if keys(&encoded)?.contains(key) {
                tx.commit().await?;
                return Ok(if resumed {
                    Admission::Resumed
                } else {
                    Admission::Duplicate
                });
            }
        }
        if row.revision != revision {
            return Ok(Admission::Retry);
        }
        let pending = input::queued(&mut *tx, &session.id).await?;
        if events
            .events
            .iter()
            .any(|event| matches!(event, SessionInputEvent::Message { .. }))
        {
            let submissions: BTreeSet<_> = pending.iter().filter_map(|row| row.session_input_id.as_ref()).collect();
            if submissions.len() >= 128
                || pending
                    .iter()
                    .map(|row| row.data.len())
                    .sum::<usize>()
                    .saturating_add(String::try_from(events)?.len())
                    > 16 * 1024 * 1024
            {
                return Ok(Admission::Full);
            }
        }
        if !agent_session::update_in_tx(&mut tx, &AgentSession::try_from((session, tenant, revision))?).await? {
            return Ok(Admission::Retry);
        }
        if let Some(turn) = turn {
            agent_session::write_turn_in_tx(&mut tx, &AgentSessionTurn::try_from(turn)?).await?;
            agent_session::claim_in_tx(&mut tx, &session.id, self.claim()).await?;
        }
        let target = input::latest_turn(&mut tx, &session.id).await?;
        record_key(&mut tx, &target.id, key).await?;
        if session.status != SessionStatus::Idle {
            enqueue(&mut tx, tenant, &target, &uuid7_str("input_"), events).await?;
            if events
                .events
                .iter()
                .any(|event| matches!(event, SessionInputEvent::Cancel))
            {
                input::set_cancel(&mut tx, &session.id, &target.id, true).await?;
            }
        }
        tx.commit().await?;
        Ok(if resumed {
            Admission::Resumed
        } else {
            Admission::Accepted
        })
    }

    async fn queued_input(&self, session: &str, state: &str) -> StoreResult<Vec<SessionItemRecord>> {
        input::queued(self.pool()?, session)
            .await?
            .into_iter()
            .filter(|row| row.session_input_state.as_deref() == Some(state))
            .map(|row| {
                Ok(SessionItemRecord {
                    output_index: None,
                    item: SessionItem::try_from(&row)?,
                    id: row.id,
                })
            })
            .collect()
    }
    pub(crate) async fn pending(&self, session: &str) -> StoreResult<Vec<SessionItemRecord>> {
        self.queued_input(session, "queued").await
    }
    pub(crate) async fn held(&self, session: &str) -> StoreResult<Vec<SessionItemRecord>> {
        self.queued_input(session, "held").await
    }
    pub(crate) async fn has_queued_input(&self, session: &str) -> StoreResult<bool> {
        Ok(input::has_input(self.pool()?, session).await?)
    }
    pub(crate) async fn cancel_requested(&self, session: &str, turn: &str) -> StoreResult<bool> {
        Ok(input::cancelled(self.pool()?, session, turn).await?)
    }

    pub(crate) async fn apply_requests(
        &self,
        tenant: &str,
        turn: &SessionTurn,
        applied: &[SessionItemRecord],
        held: &[String],
        actions: Option<&[RequiredAction]>,
    ) -> StoreResult<Vec<SessionItem>> {
        let mut tx = self.pool()?.begin().await?;
        if !agent_session::lock_in_tx(&mut tx, tenant, &turn.session_id).await? {
            return Err(StorageError::not_found("Session", &turn.session_id));
        }
        agent_session::hold_execution_in_tx(&mut tx, &turn.session_id, &turn.id, &self.owner).await?;
        let mut items = Vec::new();
        for pending in applied {
            let row = input::publish(&mut tx, &turn.session_id, &turn.id, &pending.id)
                .await?
                .ok_or_else(|| StorageError::Validation("session input was already applied".into()))?;
            items.push(SessionItem::try_from(&row)?);
        }
        for id in held {
            input::hold(&mut tx, &turn.session_id, id).await?;
        }
        if let Some(actions) = actions {
            agent_session::set_required_actions_in_tx(&mut tx, &turn.session_id, &encode_required_actions(actions)?)
                .await?;
        }
        tx.commit().await?;
        Ok(items)
    }

    pub(crate) async fn finish(
        &self,
        tenant: &str,
        revision: i64,
        session: &SessionResource,
        turn: &SessionTurn,
        require_empty: bool,
        close_subagents: bool,
    ) -> StoreResult<bool> {
        let mut tx = self.pool()?.begin().await?;
        agent_session::hold_execution_in_tx(&mut tx, &session.id, &turn.id, &self.owner).await?;
        if !agent_session::update_in_tx(&mut tx, &AgentSession::try_from((session, tenant, revision))?).await? {
            return Ok(false);
        }
        let pending = input::queued(&mut *tx, &session.id).await?;
        if require_empty && (!pending.is_empty() || input::cancelled(&mut *tx, &session.id, &turn.id).await?) {
            return Ok(false);
        }
        if !require_empty {
            for row in pending {
                let item = SessionItem::try_from(&row)?;
                if matches!(item.data, InOutItem::Input(InputItem::FunctionCallOutput(_))) && item.turn_id == turn.id {
                    input::discard_input(&mut tx, &session.id, &row.id).await?;
                }
            }
        }
        input::set_cancel(&mut tx, &session.id, &turn.id, false).await?;
        let hide = session.status == SessionStatus::Failed;
        input::finish_items(&mut tx, &turn.id, hide).await?;
        let row = AgentSessionTurn::try_from(turn)?;
        agent_session::write_turn_in_tx(&mut tx, &row).await?;
        if close_subagents {
            agent_session::close_subagents_in_tx(&mut tx, &row, hide).await?;
        }
        tx.commit().await?;
        Ok(true)
    }
}

async fn record_key(tx: &mut DbTransaction<'_>, turn: &str, key: &str) -> StoreResult<()> {
    let mut receipts = keys(&input::turn_keys(tx, turn).await?)?;
    receipts.insert(key.into());
    input::set_keys(tx, turn, &encode_keys(&receipts)?).await?;
    Ok(())
}

async fn enqueue(
    tx: &mut DbTransaction<'_>,
    tenant: &str,
    turn: &AgentSessionTurn,
    request: &str,
    events: &CreateSessionEvents,
) -> StoreResult<()> {
    let items = accepted_items(events, &turn.id)?;
    let rows = items.iter().map(encode_session).collect::<StoreResult<Vec<_>>>()?;
    for (mut row, public) in item::create_in_tx(tx, rows, None, tenant).await?.into_iter().zip(items) {
        row.session_id = Some(turn.session_id.clone());
        row.turn_id = Some(public.turn_id);
        row.agent_id = Some(turn.agent_id.clone());
        row.tenant_id = Some(tenant.into());
        input::queue(tx, &row, request).await?;
    }
    Ok(())
}
