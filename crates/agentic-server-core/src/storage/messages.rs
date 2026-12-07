//! SQLite/Postgres persistence primitives for Messages-native thread checkpoints.

use std::sync::Arc;

use super::models::message_thread;
use super::types::message_thread::{EncodedMessageThreadCheckpoint, StoredMessageThread};
use super::{DbPool, StorageError, StoreResult};
use crate::types::messages::thread::MessagesThreadOwner;

/// Internal durable thread row store. `Default` is disabled, for non-threaded core callers.
#[derive(Debug, Clone, Default)]
pub(crate) struct MessageThreadStore {
    pool: Option<Arc<DbPool>>,
}

impl MessageThreadStore {
    #[must_use]
    pub(crate) fn new(pool: Arc<DbPool>) -> Self {
        Self { pool: Some(pool) }
    }

    #[must_use]
    pub(crate) fn is_configured(&self) -> bool {
        self.pool.is_some()
    }

    fn pool(&self) -> StoreResult<&DbPool> {
        self.pool.as_deref().ok_or(StorageError::NotConfigured)
    }

    pub(crate) async fn load(
        &self,
        owner: &MessagesThreadOwner,
        id: &str,
        now: i64,
    ) -> StoreResult<Option<StoredMessageThread>> {
        message_thread::load(self.pool()?, owner, id, now)
            .await?
            .map(StoredMessageThread::try_from)
            .transpose()
    }

    pub(crate) async fn reserve(
        &self,
        owner: &MessagesThreadOwner,
        id: &str,
        token: &str,
        now: i64,
        lease_until: i64,
    ) -> StoreResult<bool> {
        Ok(message_thread::reserve(self.pool()?, owner, id, token, now, lease_until).await? == 1)
    }

    pub(crate) async fn publish(
        &self,
        owner: &MessagesThreadOwner,
        id: &str,
        checkpoint: Option<&EncodedMessageThreadCheckpoint>,
        expires_at: i64,
        parent: Option<(&MessagesThreadOwner, &str, &str)>,
        now: i64,
    ) -> StoreResult<bool> {
        let mut tx = self.pool()?.begin().await?;
        if let Some((parent_owner, parent_id, parent_token)) = parent
            && message_thread::consume_in_tx(&mut tx, parent_owner, parent_id, parent_token, now).await? != 1
        {
            return Ok(false);
        }
        if let Some(encoded) = checkpoint {
            message_thread::create_in_tx(&mut tx, owner, id, encoded.as_str(), expires_at).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(crate) async fn renew(
        &self,
        owner: &MessagesThreadOwner,
        id: &str,
        token: &str,
        now: i64,
        lease_until: i64,
    ) -> StoreResult<()> {
        message_thread::renew(self.pool()?, owner, id, token, now, lease_until).await?;
        Ok(())
    }

    pub(crate) async fn expire(&self, now: i64) -> StoreResult<()> {
        message_thread::expire(self.pool()?, now).await?;
        Ok(())
    }

    pub(crate) async fn release(&self, token: &str) -> StoreResult<()> {
        message_thread::release(self.pool()?, token).await?;
        Ok(())
    }
}
