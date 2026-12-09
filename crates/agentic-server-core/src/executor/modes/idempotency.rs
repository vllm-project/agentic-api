//! `Idempotency-Key` admission for `POST /v1/responses`.
//!
//! A keyed request claims its key before inference. A retry with the same body
//! is answered from the response the first request created; the record holds
//! only that response's id, so a deleted response is not replayed.

use std::sync::Arc;
use std::time::Duration;

use http::StatusCode;

use crate::executor::ExecutorResult;
use crate::storage::DbPool;
use crate::storage::idempotency::{IdempotencyLease, IdempotencyRecord, IdempotencyStore, IdempotencyStoreError};
use crate::types::idempotency::{IdempotencyScope, RequestHash};

/// A keyed request that cannot run or be replayed.
#[derive(Debug, thiserror::Error)]
pub enum IdempotencyError {
    #[error("a request with this Idempotency-Key is still in progress; retry after it finishes")]
    InFlight,
    #[error("this Idempotency-Key was already used with a different request body")]
    Mismatch,
    #[error(
        "a request with this Idempotency-Key already finished without a stored response to replay; \
        streamed responses are not replayed"
    )]
    NotReplayable,
}

impl IdempotencyError {
    #[must_use]
    pub fn http_status(&self) -> StatusCode {
        match self {
            Self::InFlight | Self::Mismatch | Self::NotReplayable => StatusCode::CONFLICT,
        }
    }

    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::InFlight => "idempotency_request_in_progress",
            Self::Mismatch => "idempotency_key_reuse",
            Self::NotReplayable => "idempotency_replay_unavailable",
        }
    }
}

/// What a keyed request does next.
#[derive(Debug)]
pub enum IdempotentRequest {
    /// Run the request, then complete the claim with what it created.
    Run(IdempotencyClaim),
    /// Answer with this stored response instead of running the request again.
    Replay { response_id: String },
}

/// A claimed key. Dropping it without [`Self::complete`] frees the key for a retry.
#[derive(Debug)]
pub struct IdempotencyClaim(IdempotencyLease);

impl IdempotencyClaim {
    /// Record the finished request and the stored response it created, if any.
    /// The write starts now, logs its own failure, and is not cancelled by dropping the returned future.
    pub fn complete(self, response_id: Option<String>) -> impl Future<Output = ()> + Send + 'static {
        let write = self.0.complete(response_id);
        async move {
            let _ = write.await;
        }
    }

    /// Free the key after a failed request so a retry runs it again. The delete is not cancelled by
    /// dropping the returned future; await it before answering so an immediate retry finds the key free.
    pub fn release(self) -> impl Future<Output = ()> + Send + 'static {
        self.0.release()
    }
}

/// Opt-in idempotency records. `Default` is disabled.
#[derive(Clone, Debug, Default)]
pub struct IdempotencyHandler {
    store: IdempotencyStore,
    ttl: Option<Duration>,
}

impl IdempotencyHandler {
    pub(crate) fn new(pool: Arc<DbPool>, ttl: Option<Duration>) -> Self {
        Self {
            store: IdempotencyStore::new(pool),
            ttl,
        }
    }

    /// Whether the deployment keeps idempotency records.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.ttl.is_some() && self.store.is_configured()
    }

    /// Claim `scope` for `request`, or name the stored response an earlier identical request created.
    ///
    /// Callers check [`Self::is_enabled`] first.
    ///
    /// # Errors
    /// Returns an [`IdempotencyError`] for a duplicate in flight, a different body, or a finished
    /// request with nothing to replay, and a storage error when records are unavailable.
    pub async fn claim(&self, scope: &IdempotencyScope, request: &RequestHash) -> ExecutorResult<IdempotentRequest> {
        let ttl = self.ttl.unwrap_or_default();
        match self.store.claim(scope, request, ttl).await {
            Ok(IdempotencyRecord::Claimed(lease)) => Ok(IdempotentRequest::Run(IdempotencyClaim(lease))),
            Ok(IdempotencyRecord::Completed {
                response_id: Some(response_id),
            }) => Ok(IdempotentRequest::Replay { response_id }),
            Ok(IdempotencyRecord::Completed { response_id: None }) => Err(IdempotencyError::NotReplayable.into()),
            Err(error) => Err(store_error(error)),
        }
    }

    /// Renew live claims and delete expired records. Drive every 10 seconds.
    ///
    /// # Errors
    /// Returns a storage error; an unrenewed claim lets a retry take the key over after its lease.
    pub async fn maintain(&self) -> ExecutorResult<()> {
        self.store.maintain().await.map_err(store_error)
    }

    /// Join pending record writes after request handlers drain.
    pub async fn shutdown(&self) {
        self.store.shutdown().await;
    }
}

fn store_error(error: IdempotencyStoreError) -> crate::executor::ExecutorError {
    match error {
        IdempotencyStoreError::Storage(error) => error.into(),
        // A claim never loses a lease or a write; those occur only when completing.
        IdempotencyStoreError::InFlight | IdempotencyStoreError::LeaseLost | IdempotencyStoreError::Interrupted => {
            IdempotencyError::InFlight.into()
        }
        IdempotencyStoreError::Mismatch => IdempotencyError::Mismatch.into(),
    }
}
