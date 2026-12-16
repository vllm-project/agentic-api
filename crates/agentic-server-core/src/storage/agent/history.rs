//! Session history: the items a session stores and the transaction each append completes.

use super::AgentStore;
use crate::storage::models::agent_session::{self, AgentSessionTurn};
use crate::storage::models::item::{self, Item};
use crate::storage::types::item::{encode, encode_session};
use crate::storage::{ResponseCheckpoint, ResponseMetadata, StorageError, StoreResult};
use crate::types::agent_sessions::{SessionItem, SessionSubagent, SessionTurn, SessionTurnIdentity, TurnStatus};
use crate::types::io::InOutItem;
use either::Either;

impl AgentStore {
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

    /// Appends public session items (left) and retained context (right) in one transaction.
    pub(crate) async fn persist(
        &self,
        identity: &SessionTurnIdentity,
        turn: &SessionTurn,
        items: &[Either<SessionItem, InOutItem>],
        metadata: Option<&ResponseMetadata>,
    ) -> StoreResult<()> {
        let rows = items
            .iter()
            .map(|item| match item {
                Either::Left(public) => encode_session(public),
                Either::Right(context) => encode(context),
            })
            .collect::<StoreResult<Vec<_>>>()?;
        // Only the root commits the shared tree checkpoint. Child output uses the same append transaction,
        // fenced by that root's execution lease, and publishes when its own turn finishes.
        let append = metadata.map_or(Append::Subagent(&identity.turn_id), Append::Output);
        self.insert_items(&identity.tenant_id, turn, rows, append).await?;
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
        mut rows: Vec<Item>,
        append: Append<'_>,
    ) -> StoreResult<Vec<Item>> {
        let turn = AgentSessionTurn::try_from(turn)?;
        let mut tx = self.pool()?.begin().await?;
        if !agent_session::lock_in_tx(&mut tx, tenant, &turn.session_id).await? {
            return Err(StorageError::not_found("Session", &turn.session_id));
        }
        let lease_turn = match &append {
            Append::Subagent(root) => *root,
            _ => &turn.id,
        };
        agent_session::hold_execution_in_tx(&mut tx, &turn.session_id, lease_turn, &self.owner).await?;
        // The shared insert returns exactly one row per input in input order.
        // Carry only the publication state until ownership is attached below.
        let visibility: Vec<_> = rows.iter_mut().map(|row| row.session_visibility.take()).collect();
        let mut created = item::create_in_tx(&mut tx, rows, None, tenant).await?;
        if created.len() != visibility.len() {
            return Err(StorageError::Validation("session item insertion count changed".into()));
        }
        for (row, visibility) in created.iter_mut().zip(visibility) {
            row.session_id = Some(turn.session_id.clone());
            row.turn_id = Some(turn.id.clone());
            row.agent_id = Some(turn.subagent_id.as_ref().unwrap_or(&turn.agent_id).clone());
            row.tenant_id = Some(tenant.into());
            row.session_visibility = Some(match (visibility, &append) {
                (None, _) => "context".into(),
                // All public items produced by execution become visible together when the turn finishes.
                (Some(_), Append::Output(_) | Append::Subagent(_)) => "pending".into(),
                (Some(visibility), Append::Input) => visibility,
            });
            item::attach_session_in_tx(&mut tx, row).await?;
        }
        match append {
            Append::Input => {}
            Append::Subagent(_) => agent_session::publish_subagent_in_tx(&mut tx, &turn).await?,
            Append::Output(metadata) => {
                agent_session::checkpoint_in_tx(&mut tx, &turn.id, &String::try_from(metadata)?).await?;
            }
        }
        tx.commit().await?;
        Ok(created)
    }
}

/// What a session item append completes in its transaction.
enum Append<'a> {
    Input,
    /// Child output and turn state; execution is fenced by the root turn that drives it.
    Subagent(&'a str),
    /// Inference output, with the continuation metadata it produced.
    Output(&'a ResponseMetadata),
}
