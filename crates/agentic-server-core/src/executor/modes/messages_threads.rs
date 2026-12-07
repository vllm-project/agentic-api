//! Messages-native thread orchestration over independent durable storage.

mod claude_code;
#[cfg(test)]
mod tests;
mod validation;

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::Value;
use tokio_util::task::TaskTracker;

use crate::executor::{ExecutorError, ExecutorResult, MessagesRequestContext, ParsedMessagesRequest};
use crate::storage::messages::MessageThreadStore;
use crate::storage::types::message_thread::{EncodedMessageThreadCheckpoint, MessageThreadState};
use crate::storage::{DbPool, StorageError};
use crate::types::messages::parameters::RequestField;
use crate::types::messages::thread::{
    MessageThreadCheckpoint, MessageThreadErrorBody, MessageThreadErrorCode, MessageThreadErrorDetails,
    MessageThreadErrorInfo, MessageThreadErrorKind, MessageThreadErrorType, MessageThreadParam, MessagesThreadOwner,
    ThreadFingerprint,
};
use crate::types::messages::{MessageContent, MessageParam, UpstreamServerTools};
use validation::{validate_continuation, validate_request};

pub(in crate::executor) const MAX_CHECKPOINT_BYTES: usize = 32 * 1024 * 1024;
const THREAD_TTL_SECONDS: i64 = 300;
const LEASE_SECONDS: i64 = 60;

type ActiveLeaseMap = HashMap<String, (MessagesThreadOwner, String)>;
type ActiveLeases = Mutex<ActiveLeaseMap>;

/// Thread protocol or persistence failure, separate from inference failures.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct MessagesThreadError {
    message: String,
    code: Option<MessageThreadErrorCode>,
    unsupported: Vec<String>,
    #[source]
    source: Option<StorageError>,
}

impl MessagesThreadError {
    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            unsupported: Vec::new(),
            source: None,
        }
    }

    pub(super) fn coded(code: MessageThreadErrorCode, message: impl Into<String>) -> Self {
        Self {
            code: Some(code),
            ..Self::invalid(message)
        }
    }

    #[must_use]
    pub fn code(&self) -> Option<MessageThreadErrorCode> {
        self.code
    }

    pub(crate) fn unsupported(field: &str) -> Self {
        Self {
            unsupported: vec![field.to_owned()],
            ..Self::coded(
                MessageThreadErrorCode::ThreadUnsupportedRequest,
                format!("thread does not support {field}"),
            )
        }
    }

    #[must_use]
    pub fn http_status(&self) -> http::StatusCode {
        if self.source.is_some() {
            http::StatusCode::INTERNAL_SERVER_ERROR
        } else if matches!(self.code, Some(MessageThreadErrorCode::ThreadNotFound)) {
            http::StatusCode::NOT_FOUND
        } else {
            http::StatusCode::BAD_REQUEST
        }
    }

    #[must_use]
    pub fn into_body(self) -> MessageThreadErrorBody {
        let kind = match self.http_status() {
            http::StatusCode::NOT_FOUND => MessageThreadErrorType::NotFoundError,
            http::StatusCode::INTERNAL_SERVER_ERROR => MessageThreadErrorType::ApiError,
            _ => MessageThreadErrorType::InvalidRequestError,
        };
        MessageThreadErrorBody {
            kind: MessageThreadErrorKind::Error,
            error: MessageThreadErrorInfo {
                kind,
                message: self.message,
                details: self.code.map(|error_code| MessageThreadErrorDetails {
                    error_code,
                    unsupported: self.unsupported,
                }),
            },
        }
    }
}

impl From<StorageError> for MessagesThreadError {
    fn from(error: StorageError) -> Self {
        Self {
            source: Some(error),
            ..Self::invalid("message thread storage operation failed")
        }
    }
}

#[derive(Debug, Default)]
struct ThreadServiceInner {
    storage: MessageThreadStore,
    active: ActiveLeases,
    cleanup: TaskTracker,
}

/// Protocol service backed by SQLite/Postgres. Default is disabled for stateless callers.
#[derive(Clone, Debug, Default)]
pub struct MessagesThreadStore {
    inner: Arc<ThreadServiceInner>,
}

impl MessagesThreadStore {
    #[must_use]
    pub fn new(pool: Arc<DbPool>) -> Self {
        Self {
            inner: Arc::new(ThreadServiceInner {
                storage: MessageThreadStore::new(pool),
                ..ThreadServiceInner::default()
            }),
        }
    }

    fn active_leases(&self) -> MutexGuard<'_, ActiveLeaseMap> {
        self.inner
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Loads an unexpired, continuable checkpoint without modifying its lease or lifetime.
    ///
    /// # Errors
    /// Returns typed thread-state or storage errors when the parent cannot be continued.
    pub async fn load(
        &self,
        owner: &MessagesThreadOwner,
        id: &str,
    ) -> Result<MessageThreadCheckpoint, MessagesThreadError> {
        let current = now();
        let record = self.inner.storage.load(owner, id, current).await?.ok_or_else(|| {
            MessagesThreadError::coded(
                MessageThreadErrorCode::ThreadNotFound,
                "message thread not found; replay the full conversation",
            )
        })?;
        match record.state {
            MessageThreadState::Consumed => {
                return Err(MessagesThreadError::coded(
                    MessageThreadErrorCode::ThreadAlreadyContinued,
                    "message has already been continued",
                ));
            }
            MessageThreadState::InFlight if record.lease_until > current => {
                return Err(MessagesThreadError::coded(
                    MessageThreadErrorCode::ThreadContinueInFlight,
                    "message thread continuation is in flight",
                ));
            }
            MessageThreadState::Ready | MessageThreadState::InFlight => {}
        }
        record
            .checkpoint
            .ok_or_else(|| StorageError::Validation("stored Messages checkpoint is missing".to_owned()).into())
    }

    /// Atomically reserves a validated parent across all gateway instances.
    ///
    /// # Errors
    /// Returns a state conflict or storage error if reservation fails.
    pub async fn reserve(
        &self,
        owner: MessagesThreadOwner,
        id: String,
    ) -> Result<MessageThreadLease, MessagesThreadError> {
        let token = uuid::Uuid::now_v7().to_string();
        let current = now();
        let reserved = self
            .inner
            .storage
            .reserve(&owner, &id, &token, current, current + LEASE_SECONDS)
            .await?;
        if !reserved {
            // Resolve the same typed state errors as load, without extending expiry.
            self.load(&owner, &id).await?;
            return Err(MessagesThreadError::coded(
                MessageThreadErrorCode::ThreadContinueInFlight,
                "message thread continuation is in flight",
            ));
        }
        self.active_leases().insert(token.clone(), (owner.clone(), id.clone()));
        Ok(MessageThreadLease {
            service: self.clone(),
            owner,
            id,
            token,
            completed: false,
        })
    }

    /// Consumes the parent lease and saves the completed child checkpoint in one transaction.
    /// A missing child checkpoint (refusal/fallback) still consumes the parent.
    ///
    /// # Errors
    /// Returns `PayloadTooLarge` when exceeding 32 MiB, `Conflict` when the lease was lost or mismatched, or
    /// `Persistence` on database failure.
    pub async fn publish(
        &self,
        owner: &MessagesThreadOwner,
        id: &str,
        checkpoint: Option<&MessageThreadCheckpoint>,
        mut lease: Option<MessageThreadLease>,
    ) -> ExecutorResult<()> {
        let encoded = checkpoint
            .map(EncodedMessageThreadCheckpoint::try_from)
            .transpose()
            .map_err(|source| ExecutorError::Persistence(Box::new(ExecutorError::Storage(source))))?;
        if encoded
            .as_ref()
            .is_some_and(|body| body.byte_len() > MAX_CHECKPOINT_BYTES)
        {
            return Err(ExecutorError::PayloadTooLarge(
                "message thread checkpoint exceeds 32 MiB".into(),
            ));
        }
        if lease.as_ref().is_some_and(|parent| parent.owner != *owner) {
            return Err(lease_lost());
        }
        let current = now();
        let parent = lease
            .as_ref()
            .map(|parent| (&parent.owner, parent.id.as_str(), parent.token.as_str()));
        let published = self
            .inner
            .storage
            .publish(
                owner,
                id,
                encoded.as_ref(),
                current + THREAD_TTL_SECONDS,
                parent,
                current,
            )
            .await
            .map_err(|source| ExecutorError::Persistence(Box::new(ExecutorError::Storage(source))))?;
        if !published {
            return Err(lease_lost());
        }
        if let Some(parent) = &mut lease {
            parent.completed = true;
        }
        Ok(())
    }

    /// Renew active leases and expire old records, without keeping an in-memory history cache.
    ///
    /// # Errors
    /// Returns a storage failure; an expired lease cannot publish a stale completion.
    pub async fn maintain(&self) -> Result<(), MessagesThreadError> {
        if !self.inner.storage.is_configured() {
            return Ok(());
        }
        let active: Vec<_> = self
            .active_leases()
            .iter()
            .map(|(token, (owner, id))| (token.clone(), owner.clone(), id.clone()))
            .collect();
        for (token, owner, id) in active {
            let current = now();
            self.inner
                .storage
                .renew(&owner, &id, &token, current, current + LEASE_SECONDS)
                .await?;
        }
        self.inner.storage.expire(now()).await?;
        Ok(())
    }

    /// Joins every cancellation cleanup operation after request handlers drain.
    pub async fn shutdown(&self) {
        self.inner.cleanup.close();
        self.inner.cleanup.wait().await;
    }

    #[must_use]
    pub fn owner(&self, components: &[&[u8]]) -> MessagesThreadOwner {
        MessagesThreadOwner::from_components(components)
    }

    /// Validate and rehydrate an already-decoded Messages thread request.
    ///
    /// # Errors
    /// Returns typed protocol, storage, or cross-instance reservation errors before inference.
    pub async fn prepare(
        &self,
        mut parsed: ParsedMessagesRequest,
        owner: MessagesThreadOwner,
        betas: Vec<String>,
    ) -> Result<PreparedMessagesThread, MessagesThreadError> {
        if !self.inner.storage.is_configured() {
            return Err(StorageError::NotConfigured.into());
        }
        let request = &mut parsed.typed;
        let claude_code = claude_code::enabled(&betas);
        if claude_code {
            claude_code::normalize_attribution(&mut request.system);
        }
        validate_request(request, &betas)?;
        let betas = betas.into_iter().collect::<BTreeSet<_>>();
        let fingerprint = ThreadFingerprint::from(&*request);
        let mut lease = None;
        let checkpoint = match request
            .thread
            .take()
            .ok_or_else(|| MessagesThreadError::invalid("missing thread"))?
        {
            MessageThreadParam::Create => MessageThreadCheckpoint {
                messages: Vec::new(),
                system: request.system.as_ref().cloned(),
                tools: request.tools.as_ref().cloned(),
                fingerprint,
                betas,
                paused: false,
            },
            MessageThreadParam::Continue { previous_message_id } => {
                let stored = self.load(&owner, &previous_message_id).await?;
                if claude_code {
                    claude_code::validate_repeated_fields(request, &stored)?;
                }
                validate_continuation(request, &stored, &fingerprint, &betas)?;
                request.system = stored.system.clone().map_or(RequestField::Missing, RequestField::Value);
                request.tools = stored.tools.clone().map_or(RequestField::Missing, RequestField::Value);
                if validation::cache_breakpoints(request) > 4 {
                    return Err(MessagesThreadError::unsupported("cache_control"));
                }
                lease = Some(self.reserve(owner.clone(), previous_message_id).await?);
                let MessageThreadCheckpoint {
                    mut messages,
                    system,
                    tools,
                    ..
                } = stored;
                messages.append(&mut request.messages);
                request.messages = messages;
                MessageThreadCheckpoint {
                    messages: Vec::new(),
                    system,
                    tools,
                    fingerprint,
                    betas,
                    paused: false,
                }
            }
        };
        let turn = MessagesThreadTurn {
            service: self.clone(),
            lease,
            owner,
            checkpoint,
            message_id: format!("msg_{}", uuid::Uuid::now_v7().simple()),
        };
        Ok(PreparedMessagesThread { parsed, turn })
    }
}

/// Cancellation-safe lease; asynchronous release tasks are tracked and joined.
#[derive(Debug)]
pub struct MessageThreadLease {
    service: MessagesThreadStore,
    owner: MessagesThreadOwner,
    id: String,
    token: String,
    completed: bool,
}

impl Drop for MessageThreadLease {
    fn drop(&mut self) {
        self.service.active_leases().remove(&self.token);
        if self.completed || !self.service.inner.storage.is_configured() {
            return;
        }
        let storage = self.service.inner.storage.clone();
        let token = self.token.clone();
        if tokio::runtime::Handle::try_current().is_err() {
            tracing::warn!("message thread lease dropped outside runtime; it will expire");
            return;
        }
        self.service.inner.cleanup.spawn(async move {
            if let Err(error) = storage.release(&token).await {
                tracing::error!(%error, "failed to release message thread lease; it will expire");
            }
        });
    }
}

fn lease_lost() -> ExecutorError {
    ExecutorError::Conflict("message thread continuation lease was lost".into())
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[derive(Debug)]
pub struct PreparedMessagesThread {
    parsed: ParsedMessagesRequest,
    turn: MessagesThreadTurn,
}

impl PreparedMessagesThread {
    /// Enter the existing Messages loop without translating to Responses objects.
    ///
    /// # Errors
    /// Returns an existing Messages validation error for an invalid restored request.
    pub fn into_context(mut self, upstream: &UpstreamServerTools) -> ExecutorResult<MessagesRequestContext> {
        self.parsed.project_thread_history()?;
        let mut context = MessagesRequestContext::new(self.parsed, upstream)?;
        context.thread = Some(self.turn);
        Ok(context)
    }
}

/// Whether a completed upstream round may seed another thread turn. Decide
/// from the original round before removing calls that the client cannot see.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::executor) enum ThreadRetention {
    Discard,
    Ready,
    Paused,
}

impl ThreadRetention {
    pub(in crate::executor) fn for_response(stop_reason: Option<&str>, has_tool_call: bool) -> Self {
        match stop_reason {
            Some("pause_turn") => Self::Paused,
            Some("end_turn" | "stop_sequence" | "tool_use") => Self::Ready,
            Some("max_tokens") if !has_tool_call => Self::Ready,
            _ => Self::Discard,
        }
    }
}

#[derive(Debug)]
pub(in crate::executor) struct MessagesThreadTurn {
    service: MessagesThreadStore,
    lease: Option<MessageThreadLease>,
    owner: MessagesThreadOwner,
    checkpoint: MessageThreadCheckpoint,
    pub(in crate::executor) message_id: String,
}

impl MessagesThreadTurn {
    pub(in crate::executor) async fn complete(
        mut self,
        history: &Value,
        content: &Value,
        retention: ThreadRetention,
    ) -> ExecutorResult<()> {
        let checkpoint = match retention {
            ThreadRetention::Discard => None,
            ThreadRetention::Ready | ThreadRetention::Paused => {
                self.checkpoint.messages =
                    serde_json::from_value(history.clone()).map_err(ExecutorError::UpstreamProtocol)?;
                self.checkpoint.messages.push(MessageParam {
                    role: "assistant".to_owned(),
                    content: serde_json::from_value::<MessageContent>(content.clone())
                        .map_err(ExecutorError::UpstreamProtocol)?,
                });
                self.checkpoint.paused = retention == ThreadRetention::Paused;
                Some(&self.checkpoint)
            }
        };
        self.service
            .publish(&self.owner, &self.message_id, checkpoint, self.lease)
            .await
    }
}
