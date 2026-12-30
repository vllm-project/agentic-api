//! Session history: the items a session stores and the transaction each append completes.

use super::AgentStore;
use crate::storage::models::agent_session::{self, AgentSessionTurn};
use crate::storage::models::item::{self, Item};
use crate::storage::pool::DbTransaction;
use crate::storage::types::item::{ItemKind, ItemMetadata, encode, encode_session};
use crate::storage::{ResponseCheckpoint, ResponseMetadata, StorageError, StoreResult};
use crate::types::agent_sessions::{
    SessionItem, SessionSubagent, SessionTurn, SessionTurnIdentity, SubagentTurnOutput, TurnStatus,
};
use crate::types::io::InOutItem;
use either::Either;
use std::collections::HashMap;

impl AgentStore {
    /// Restore each live turn's next output index from its existing public items, including parked output.
    pub(crate) async fn output_offsets(&self, session: &str, root_turn: &str) -> StoreResult<HashMap<String, usize>> {
        let mut offsets = HashMap::<String, usize>::new();
        for (turn, metadata) in item::session_output_metadata(self.pool()?, session, root_turn).await? {
            if ItemMetadata::try_from(metadata.as_str())?.kind == ItemKind::Output {
                let next = offsets.entry(turn).or_default();
                *next = next
                    .checked_add(1)
                    .ok_or_else(|| StorageError::Validation("too many turn outputs".into()))?;
            }
        }
        Ok(offsets)
    }

    /// Load session-owned rows through the same item codec and checkpoint used by Responses.
    pub(crate) async fn rehydrate(
        &self,
        session: &str,
    ) -> StoreResult<(ResponseCheckpoint, Vec<SessionItem>, Option<TurnStatus>)> {
        let (mut turn, rows) = agent_session::history(self.pool()?, session)
            .await?
            .ok_or_else(|| StorageError::not_found("Session", session))?;
        let metadata = turn
            .as_mut()
            .and_then(|turn| turn.execution_metadata.take())
            .as_deref()
            .map(ResponseMetadata::try_from)
            .transpose()?
            .unwrap_or_default();
        let items = rows
            .iter()
            .map(SessionItem::try_from)
            .collect::<StoreResult<Vec<_>>>()?;
        Ok((
            ResponseCheckpoint {
                metadata,
                durable: true,
                history_item_ids: rows.into_iter().map(|row| row.id).collect(),
                ..ResponseCheckpoint::default()
            },
            items,
            turn.map(SessionTurn::try_from).transpose()?.map(|turn| turn.status),
        ))
    }

    /// Appends public session items (left) and retained context (right), the subagent turns this execution
    /// finished or parked, and the coordinator checkpoint in one transaction, so a restart never restores a
    /// tree that disagrees with stored child turns.
    pub(crate) async fn persist(
        &self,
        identity: &SessionTurnIdentity,
        turn: &SessionTurn,
        items: &[Either<SessionItem, InOutItem>],
        metadata: &ResponseMetadata,
        subagents: &[SubagentTurnOutput],
    ) -> StoreResult<()> {
        let rows = items
            .iter()
            .map(|item| match item {
                Either::Left(public) => encode_session(public),
                Either::Right(context) => encode(context),
            })
            .collect::<StoreResult<Vec<_>>>()?;
        let subagents = subagents
            .iter()
            .map(|output| {
                let rows = output.items.iter().map(encode_session).collect::<StoreResult<_>>()?;
                Ok((AgentSessionTurn::try_from(&output.turn)?, rows))
            })
            .collect::<StoreResult<_>>()?;
        self.insert_items(&identity.tenant_id, turn, rows, Append::Output(metadata, subagents))
            .await?;
        Ok(())
    }

    pub(crate) async fn continuation_input(&self, session: &str) -> StoreResult<Vec<SessionItem>> {
        agent_session::continuation_input(self.pool()?, session)
            .await?
            .iter()
            .map(SessionItem::try_from)
            .collect()
    }

    pub(crate) async fn start_subagent(
        &self,
        tenant: &str,
        root_turn: &str,
        turn: &SessionTurn,
        subagent: Option<&SessionSubagent>,
    ) -> StoreResult<()> {
        let mut tx = self.pool()?.begin().await?;
        if !agent_session::lock_in_tx(&mut tx, tenant, &turn.session_id).await? {
            return Err(StorageError::not_found("Session", &turn.session_id));
        }
        agent_session::hold_execution_in_tx(&mut tx, &turn.session_id, root_turn, &self.owner).await?;
        let mut row = AgentSessionTurn::try_from(turn)?;
        row.subagent_details = subagent.map(String::try_from).transpose()?;
        agent_session::write_turn_in_tx(&mut tx, &row).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Stores client input that was not queued, such as the input that creates a session.
    pub(crate) async fn create_items(
        &self,
        tenant: &str,
        turn: &SessionTurn,
        items: &[SessionItem],
    ) -> StoreResult<Vec<SessionItem>> {
        let rows = items.iter().map(encode_session).collect::<StoreResult<Vec<_>>>()?;
        self.insert_items(tenant, turn, rows, Append::Input)
            .await?
            .iter()
            .map(SessionItem::try_from)
            .collect()
    }

    async fn insert_items(
        &self,
        tenant: &str,
        turn: &SessionTurn,
        rows: Vec<Item>,
        append: Append<'_>,
    ) -> StoreResult<Vec<Item>> {
        let turn = AgentSessionTurn::try_from(turn)?;
        let mut tx = self.pool()?.begin().await?;
        if !agent_session::lock_in_tx(&mut tx, tenant, &turn.session_id).await? {
            return Err(StorageError::not_found("Session", &turn.session_id));
        }
        agent_session::hold_execution_in_tx(&mut tx, &turn.session_id, &turn.id, &self.owner).await?;
        let Append::Output(metadata, subagents) = append else {
            let created = attach_in_tx(&mut tx, tenant, &turn, rows, false).await?;
            tx.commit().await?;
            return Ok(created);
        };
        for (subagent, rows) in subagents {
            attach_in_tx(&mut tx, tenant, &subagent, rows, true).await?;
            agent_session::publish_subagent_in_tx(&mut tx, &subagent).await?;
        }
        let created = attach_in_tx(&mut tx, tenant, &turn, rows, true).await?;
        agent_session::checkpoint_in_tx(&mut tx, &turn.id, &String::try_from(metadata)?).await?;
        tx.commit().await?;
        Ok(created)
    }
}

/// Inserts one turn's rows through the shared item insert and attaches their session ownership.
/// Public execution output stays pending until its turn finishes.
async fn attach_in_tx(
    tx: &mut DbTransaction<'_>,
    tenant: &str,
    turn: &AgentSessionTurn,
    mut rows: Vec<Item>,
    output: bool,
) -> StoreResult<Vec<Item>> {
    // The shared insert returns exactly one row per input in input order.
    // Carry only the publication state until ownership is attached below.
    let visibility: Vec<_> = rows.iter_mut().map(|row| row.session_visibility.take()).collect();
    let mut created = item::create_in_tx(tx, rows, None).await?;
    if created.len() != visibility.len() {
        return Err(StorageError::Validation("session item insertion count changed".into()));
    }
    for (row, visibility) in created.iter_mut().zip(visibility) {
        row.session_id = Some(turn.session_id.clone());
        row.turn_id = Some(turn.id.clone());
        row.agent_id = Some(turn.subagent_id.as_ref().unwrap_or(&turn.agent_id).clone());
        row.tenant_id = Some(tenant.into());
        row.session_visibility = Some(match visibility {
            None => "context".into(),
            Some(_) if output => "pending".into(),
            Some(visibility) => visibility,
        });
        item::attach_session_in_tx(tx, row).await?;
    }
    Ok(created)
}

/// What a session item append completes in its transaction.
enum Append<'a> {
    Input,
    /// Root inference output, with the continuation metadata and the subagent turns it covers.
    Output(&'a ResponseMetadata, Vec<(AgentSessionTurn, Vec<Item>)>),
}
