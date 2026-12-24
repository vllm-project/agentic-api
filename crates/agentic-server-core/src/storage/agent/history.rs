//! Session history: the items a session stores and the transaction each append completes.

use super::AgentStore;
use crate::storage::models::agent_session::{self, AgentSessionTurn};
use crate::storage::models::agent_session_request;
use crate::storage::models::item::{self, Item};
use crate::storage::types::agent_session::PendingSessionRequest;
use crate::storage::types::agent_session::encode_required_actions;
use crate::storage::types::item::{encode, encode_session};
use crate::storage::{ResponseCheckpoint, ResponseMetadata, StorageError, StoreResult};
use crate::types::agent_sessions::{RequiredAction, SessionItem, SessionTurn};
use crate::types::io::{InOutItem, InputItem};

impl AgentStore {
    /// Load session-owned rows through the same item codec and checkpoint used by Responses.
    pub(crate) async fn rehydrate(&self, session: &str) -> StoreResult<(ResponseCheckpoint, Vec<SessionItem>)> {
        let (metadata, rows) = agent_session::history(self.pool()?, session)
            .await?
            .ok_or_else(|| StorageError::not_found("Session", session))?;
        let metadata = metadata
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
        ))
    }

    /// Appends client-facing items and their session addresses in one transaction.
    pub(crate) async fn persist(
        &self,
        tenant: &str,
        turn: &SessionTurn,
        items: &[InOutItem],
        metadata: &ResponseMetadata,
    ) -> StoreResult<()> {
        let rows = items
            .iter()
            .map(|item| {
                if let Some(public) = SessionItem::from_canonical(item.clone(), &turn.id)
                    .map_err(|_| StorageError::Validation("unsupported session item".into()))?
                {
                    let mut row = encode_session(&public)?;
                    // A hosted answer arrives with the call. Publish both when the turn finishes.
                    if matches!(item, InOutItem::Input(InputItem::FunctionCallOutput(_))) {
                        row.session_visibility = Some("pending".into());
                    }
                    return Ok(row);
                }
                encode(item)
            })
            .collect::<StoreResult<Vec<_>>>()?;
        self.insert_items(tenant, turn, rows, Append::Output(metadata)).await?;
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

    /// Stores the input applied from queued requests and, in the same transaction, leaves only each request's held
    /// messages queued and writes the `required_actions` its tool results left, so each input is applied exactly once.
    pub(crate) async fn apply_requests(
        &self,
        tenant: &str,
        turn: &SessionTurn,
        items: &[SessionItem],
        acknowledged: &[PendingSessionRequest],
        required_actions: Option<&[RequiredAction]>,
    ) -> StoreResult<Vec<SessionItem>> {
        let rows = items.iter().map(encode_session).collect::<StoreResult<Vec<_>>>()?;
        let acknowledged = acknowledged
            .iter()
            .map(|request| {
                let held = request.held.then(|| String::try_from(&request.input)).transpose()?;
                Ok((request.id.as_str(), held))
            })
            .collect::<StoreResult<Vec<_>>>()?;
        let required_actions = required_actions.map(encode_required_actions).transpose()?;
        self.insert_items(
            tenant,
            turn,
            rows,
            Append::Requests {
                acknowledged,
                required_actions,
            },
        )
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
        agent_session::hold_execution_in_tx(&mut tx, &turn.session_id, &turn.id, &self.owner).await?;
        // The shared insert returns exactly one row per input in input order.
        // Carry only the publication state until ownership is attached below.
        let visibility: Vec<_> = rows.iter_mut().map(|row| row.session_visibility.take()).collect();
        let mut created = item::create_in_tx(&mut tx, rows, None).await?;
        if created.len() != visibility.len() {
            return Err(StorageError::Validation("session item insertion count changed".into()));
        }
        for (row, visibility) in created.iter_mut().zip(visibility) {
            row.session_id = Some(turn.session_id.clone());
            row.turn_id = Some(turn.id.clone());
            row.agent_id = Some(turn.agent_id.clone());
            row.tenant_id = Some(tenant.into());
            row.session_visibility = Some(visibility.unwrap_or_else(|| "context".into()));
            item::attach_session_in_tx(&mut tx, row).await?;
        }
        match append {
            Append::Input => {}
            Append::Requests {
                acknowledged,
                required_actions,
            } => {
                for (id, held) in acknowledged {
                    agent_session_request::acknowledge_in_tx(&mut tx, id, held.as_deref()).await?;
                }
                if let Some(actions) = required_actions {
                    agent_session::set_required_actions_in_tx(&mut tx, &turn.session_id, &actions).await?;
                }
            }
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
    /// Input applied from queued requests. Only their held messages stay queued; tool results update the session's
    /// required actions.
    Requests {
        acknowledged: Vec<(&'a str, Option<String>)>,
        required_actions: Option<String>,
    },
    /// Inference output, with the continuation metadata it produced.
    Output(&'a ResponseMetadata),
}
