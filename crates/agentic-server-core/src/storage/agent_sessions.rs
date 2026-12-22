//! Typed persistence for managed sessions. Only the session mode calls this store.

use super::models::agent_session_request::{self, Admission, RequestAdmission, TurnCompletion};
use super::types::agent_session::PendingSessionRequest;
use crate::types::agent_sessions::events::CreateSessionEvents;
use crate::utils::common::uuid7_str;

use std::sync::Arc;

use super::models::agent_session;
use super::types::agent_session::SessionItemReference;
use super::{DbPool, StoreResult};
use crate::types::agent_sessions::{SessionResource, SessionStatus, SessionTurn};

#[derive(Clone, Debug)]
pub struct AgentSessionStore {
    pool: Arc<DbPool>,
}

impl AgentSessionStore {
    #[must_use]
    pub fn new(pool: Arc<DbPool>) -> Self {
        Self { pool }
    }

    pub(crate) async fn create(&self, tenant: &str, conversation: &str, session: &SessionResource) -> StoreResult<()> {
        agent_session::create(
            &self.pool,
            &session.id,
            tenant,
            conversation,
            session.created_at,
            &String::try_from(session)?,
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn get(&self, tenant: &str, id: &str) -> StoreResult<Option<(SessionResource, i64, bool)>> {
        agent_session::get(&self.pool, id, tenant)
            .await?
            .map(|row| {
                let revision = row.revision;
                let deleted = row.deleted != 0;
                Ok((row.try_into()?, revision, deleted))
            })
            .transpose()
    }

    pub(crate) async fn list(&self, tenant: &str) -> StoreResult<Vec<SessionResource>> {
        agent_session::list(&self.pool, tenant)
            .await?
            .into_iter()
            .map(TryInto::try_into)
            .collect()
    }

    pub(crate) async fn conversation(&self, tenant: &str, id: &str) -> StoreResult<Option<String>> {
        Ok(agent_session::get(&self.pool, id, tenant)
            .await?
            .and_then(|row| row.conversation_id))
    }

    pub(crate) async fn update(&self, tenant: &str, revision: i64, session: &SessionResource) -> StoreResult<bool> {
        Ok(agent_session::update(&self.pool, &session.id, tenant, revision, &String::try_from(session)?).await?)
    }

    pub(crate) async fn delete(&self, tenant: &str, id: &str) -> StoreResult<bool> {
        Ok(agent_session::delete(&self.pool, id, tenant).await?)
    }

    pub(crate) async fn write_turn(&self, turn: &SessionTurn) -> StoreResult<()> {
        agent_session::write_turn(
            &self.pool,
            &turn.id,
            &turn.session_id,
            turn.created_at,
            &String::try_from(turn)?,
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn turns(&self, session: &str) -> StoreResult<Vec<SessionTurn>> {
        agent_session::turns(&self.pool, session)
            .await?
            .into_iter()
            .map(TryInto::try_into)
            .collect()
    }

    pub(crate) async fn link_item(
        &self,
        session: &str,
        turn: &str,
        source_id: &str,
        published: bool,
    ) -> StoreResult<()> {
        agent_session::write_item(&self.pool, source_id, session, turn, published).await?;
        Ok(())
    }

    pub(crate) async fn items(&self, session: &str, include_pending: bool) -> StoreResult<Vec<SessionItemReference>> {
        Ok(agent_session::items(&self.pool, session, include_pending)
            .await?
            .into_iter()
            .map(|row| SessionItemReference {
                id: row.id,
                turn_id: row.turn_id,
                failed: row.failed != 0,
                tool_error: row.tool_error,
            })
            .collect())
    }

    pub(crate) async fn mark_failed(&self, id: &str, error: Option<&str>) -> StoreResult<()> {
        Ok(agent_session::mark_failed(&self.pool, id, error).await?)
    }

    pub(crate) async fn publish_turn_items(&self, turn: &str) -> StoreResult<()> {
        Ok(agent_session::publish_turn_items(&self.pool, turn).await?)
    }
}

impl AgentSessionStore {
    pub(crate) async fn admit(
        &self,
        tenant: &str,
        revision: i64,
        session: &SessionResource,
        turn: Option<&SessionTurn>,
        key: &str,
        input: &CreateSessionEvents,
    ) -> StoreResult<Admission> {
        use crate::types::agent_sessions::events::SessionInputEvent;
        let turn_snapshot = turn.map(String::try_from).transpose()?;
        let payload = String::try_from(input)?;
        Ok(agent_session_request::admit(
            &self.pool,
            RequestAdmission {
                id: &uuid7_str("input_"),
                session: &session.id,
                tenant,
                revision,
                key,
                payload: (session.status != SessionStatus::Idle).then_some(payload.as_str()),
                cancel: session.status != SessionStatus::Idle
                    && input
                        .events
                        .iter()
                        .any(|event| matches!(event, SessionInputEvent::Cancel)),
                snapshot: &String::try_from(session)?,
                turn: turn
                    .zip(turn_snapshot.as_deref())
                    .map(|(turn, snapshot)| (turn.id.as_str(), turn.created_at, snapshot)),
            },
        )
        .await?)
    }

    pub(crate) async fn pending(&self, session: &str) -> StoreResult<Vec<PendingSessionRequest>> {
        agent_session_request::pending(&self.pool, session)
            .await?
            .into_iter()
            .map(TryInto::try_into)
            .collect()
    }

    pub(crate) async fn acknowledge(&self, id: &str) -> StoreResult<()> {
        Ok(agent_session_request::acknowledge(&self.pool, id).await?)
    }

    pub(crate) async fn cancel_requested(&self, session: &str) -> StoreResult<bool> {
        Ok(agent_session_request::cancel_requested(&self.pool, session).await?)
    }

    pub(crate) async fn finish_if_empty(
        &self,
        tenant: &str,
        revision: i64,
        session: &SessionResource,
        turn: &SessionTurn,
    ) -> StoreResult<bool> {
        Ok(agent_session_request::finish_if_empty(
            &self.pool,
            TurnCompletion {
                session: &session.id,
                tenant,
                revision,
                snapshot: &String::try_from(session)?,
                turn_id: &turn.id,
                turn_snapshot: &String::try_from(turn)?,
            },
        )
        .await?)
    }

    pub(crate) async fn admitted(&self, session: &str, key: &str) -> StoreResult<bool> {
        Ok(agent_session_request::admitted(&self.pool, session, key).await?)
    }
}
