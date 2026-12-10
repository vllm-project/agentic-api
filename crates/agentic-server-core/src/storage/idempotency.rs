//! SQLite/Postgres records for `Idempotency-Key` requests.
//!
//! A request claims its key under a short renewable lease before inference, so a
//! duplicate on any gateway instance is rejected while it runs. Completion stores
//! only the id of the response the request created; the response itself stays in
//! its own table and is read from there on replay.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio_util::task::TaskTracker;

use super::models::idempotency_key::{self, Claim};
use super::types::idempotency_key::IdempotencyKeyState;
use super::{DbPool, StorageError};
use crate::types::idempotency::{IdempotencyScope, RequestHash};

const LEASE_SECONDS: i64 = 60;

type ActiveLeases = Mutex<HashMap<String, IdempotencyScope>>;

#[derive(Debug, thiserror::Error)]
pub enum IdempotencyStoreError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("a request with this idempotency key is in flight")]
    InFlight,
    #[error("this idempotency key was used with a different request body")]
    Mismatch,
    #[error("the idempotency key lease was lost")]
    LeaseLost,
    #[error("the idempotency record write stopped before it finished")]
    Interrupted,
}

impl From<sqlx::Error> for IdempotencyStoreError {
    fn from(error: sqlx::Error) -> Self {
        Self::Storage(StorageError::Database(error))
    }
}

/// What a request finds when it presents its key.
#[derive(Debug)]
pub enum IdempotencyRecord {
    /// The key is new to this scope, or free again: run the request.
    Claimed(IdempotencyLease),
    /// An earlier request with the same body finished and created this response, if any.
    Completed { response_id: Option<String> },
}

#[derive(Debug, Default)]
struct Inner {
    pool: Option<Arc<DbPool>>,
    active: ActiveLeases,
    tasks: TaskTracker,
}

/// Durable idempotency record store. `Default` is disabled.
#[derive(Debug, Clone, Default)]
pub struct IdempotencyStore {
    inner: Arc<Inner>,
}

impl IdempotencyStore {
    #[must_use]
    pub fn new(pool: Arc<DbPool>) -> Self {
        Self {
            inner: Arc::new(Inner {
                pool: Some(pool),
                ..Inner::default()
            }),
        }
    }

    #[must_use]
    pub fn is_configured(&self) -> bool {
        self.inner.pool.is_some()
    }

    fn pool(&self) -> Result<&DbPool, IdempotencyStoreError> {
        self.inner
            .pool
            .as_deref()
            .ok_or_else(|| StorageError::NotConfigured.into())
    }

    /// Claim `scope` for `request` across all gateway instances, or report the earlier request's outcome.
    /// A completed record is kept for `ttl` after it completes.
    ///
    /// # Errors
    /// Returns [`IdempotencyStoreError::InFlight`] while another request holds the key,
    /// [`IdempotencyStoreError::Mismatch`] when the key was used with a different body,
    /// or a database error.
    pub async fn claim(
        &self,
        scope: &IdempotencyScope,
        request: &RequestHash,
        ttl: Duration,
    ) -> Result<IdempotencyRecord, IdempotencyStoreError> {
        let pool = self.pool()?;
        let token = uuid::Uuid::now_v7().to_string();
        let now = now();
        let claim = Claim {
            scope,
            request,
            token: &token,
            now,
            lease_until: now + LEASE_SECONDS,
            expires_at: now.saturating_add(ttl_seconds(ttl)),
        };
        if idempotency_key::insert(pool, &claim).await? == 1 || idempotency_key::take_over(pool, &claim).await? == 1 {
            self.inner
                .active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(token.clone(), scope.clone());
            return Ok(IdempotencyRecord::Claimed(IdempotencyLease {
                store: self.clone(),
                scope: scope.clone(),
                token,
                ttl,
                finished: false,
            }));
        }
        // The holder released or the record expired between the two writes; a retry claims it.
        let row = idempotency_key::load(pool, scope, now)
            .await?
            .ok_or(IdempotencyStoreError::InFlight)?;
        if row.request_hash != request.as_str() {
            return Err(IdempotencyStoreError::Mismatch);
        }
        match row.state {
            IdempotencyKeyState::InFlight => Err(IdempotencyStoreError::InFlight),
            IdempotencyKeyState::Completed => Ok(IdempotencyRecord::Completed {
                response_id: row.response_id,
            }),
        }
    }

    /// Renew live leases and delete expired records, including those kept from before records were turned off.
    /// Drive every 10 seconds.
    ///
    /// # Errors
    /// Returns a database error; a lease that is not renewed lets a retry take the key over.
    pub async fn maintain(&self) -> Result<(), IdempotencyStoreError> {
        let Some(pool) = &self.inner.pool else {
            return Ok(());
        };
        let active: Vec<_> = self
            .inner
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(token, scope)| (token.clone(), scope.clone()))
            .collect();
        for (token, scope) in active {
            idempotency_key::renew(pool.as_ref(), &scope, &token, now(), now() + LEASE_SECONDS).await?;
        }
        idempotency_key::expire(pool.as_ref(), now()).await?;
        Ok(())
    }

    /// Join every completion and release write after request handlers drain.
    pub async fn shutdown(&self) {
        self.inner.tasks.close();
        self.inner.tasks.wait().await;
    }
}

/// A claimed key. Dropping it without [`Self::complete`] releases the key, so a retry runs the request again.
#[derive(Debug)]
pub struct IdempotencyLease {
    store: IdempotencyStore,
    scope: IdempotencyScope,
    token: String,
    ttl: Duration,
    finished: bool,
}

impl IdempotencyLease {
    /// Record that the request finished and created `response_id`, if it stored one.
    /// The write starts now, runs to completion, and logs a failure; the returned future only waits for its result.
    ///
    /// # Errors
    /// The future returns [`IdempotencyStoreError::LeaseLost`] when another request took the key over,
    /// or a database error.
    pub fn complete(
        mut self,
        response_id: Option<String>,
    ) -> impl Future<Output = Result<(), IdempotencyStoreError>> + Send + 'static {
        self.finished = true;
        let scope = self.scope.clone();
        let token = self.token.clone();
        let expires_at = now().saturating_add(ttl_seconds(self.ttl));
        let write = self.store.inner.pool.clone().map(|pool| {
            self.store.inner.tasks.spawn(async move {
                let result =
                    match idempotency_key::complete(pool.as_ref(), &scope, &token, response_id.as_deref(), expires_at)
                        .await
                    {
                        Ok(1) => Ok(()),
                        Ok(_) => Err(IdempotencyStoreError::LeaseLost),
                        Err(error) => Err(error.into()),
                    };
                if let Err(error) = &result {
                    tracing::warn!(%error, "failed to record a completed idempotency key; a retry may run again");
                }
                result
            })
        });
        async move {
            let write = write.ok_or(StorageError::NotConfigured)?;
            write.await.map_err(|_| IdempotencyStoreError::Interrupted)?
        }
    }

    /// Free the key so a retry runs the request again. The delete starts now and runs to completion;
    /// the returned future only waits for it, so a client told about the failure can retry at once.
    pub fn release(mut self) -> impl Future<Output = ()> + Send + 'static {
        let release = self.start_release();
        async move {
            if let Some(release) = release {
                let _ = release.await;
            }
        }
    }

    fn start_release(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        if std::mem::replace(&mut self.finished, true) {
            return None;
        }
        let pool = self.store.inner.pool.clone()?;
        if tokio::runtime::Handle::try_current().is_err() {
            tracing::warn!("idempotency key lease dropped outside runtime; it will expire");
            return None;
        }
        let scope = self.scope.clone();
        let token = self.token.clone();
        Some(self.store.inner.tasks.spawn(async move {
            if let Err(error) = idempotency_key::release(pool.as_ref(), &scope, &token).await {
                tracing::error!(%error, "failed to release idempotency key lease; it will expire");
            }
        }))
    }
}

impl Drop for IdempotencyLease {
    fn drop(&mut self) {
        self.store
            .inner
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.token);
        self.start_release();
    }
}

fn ttl_seconds(ttl: Duration) -> i64 {
    i64::try_from(ttl.as_secs()).unwrap_or(i64::MAX)
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}
