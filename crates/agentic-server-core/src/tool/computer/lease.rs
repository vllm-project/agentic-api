//! One response's hold on its browser session: the lease that takes the session from the pool on the first call,
//! serializes the response's calls, and returns the session to the pool, kept for a continuation, when the request
//! that holds it ends.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard};

use super::pool::{PooledSession, SessionOpenError, SessionPool};
use super::session::BrowserSession;

/// Where a response's lease looks for and leaves its session.
#[derive(Debug, Clone)]
pub(crate) struct ComputerScope {
    /// This response; its session is kept under this id when it ends.
    pub(crate) response_id: String,
    /// The response it continues, whose session it takes.
    pub(crate) predecessor: Option<String>,
    /// Whether a later response can continue this one (`store`, or a WebSocket session), so the session is kept.
    pub(crate) keep: bool,
}

/// How the response came by its session, for the model-facing report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionOrigin {
    /// The session this response already used, or its predecessor's.
    Continued,
    /// A new session; the response continues none.
    Opened,
    /// A new session, because the predecessor's is gone (expired, taken by another continuation, another replica).
    Replaced,
}

/// One response's hold on its browser session. The session is taken when the first computer call runs, and kept
/// for a continuation when the response ends.
pub(crate) struct ComputerLease {
    pool: Arc<SessionPool>,
    scope: ComputerScope,
    state: AsyncMutex<LeaseState>,
    /// The response was stored before the lease was released.
    committed: AtomicBool,
}

enum LeaseState {
    Untouched,
    Held(PooledSession),
    /// The session was closed (it broke, or a call was cut short); the next call opens a new one.
    Lost,
}

/// A lease's session, held for one call. Dropping it returns the session to the lease if it can run another batch;
/// a call cut short (timeout, cancellation) leaves the session busy, and it is closed instead.
pub(crate) struct LeasedSession<'a> {
    guard: AsyncMutexGuard<'a, LeaseState>,
    session: Option<PooledSession>,
    pub(crate) origin: SessionOrigin,
}

impl LeasedSession<'_> {
    pub(crate) fn session(&mut self) -> Option<&mut BrowserSession> {
        self.session.as_mut().map(|pooled| &mut pooled.session)
    }
}

impl Drop for LeasedSession<'_> {
    fn drop(&mut self) {
        *self.guard = match self.session.take() {
            Some(pooled) if pooled.session.is_reusable() => LeaseState::Held(pooled),
            Some(_) | None => LeaseState::Lost,
        };
    }
}

impl ComputerLease {
    pub(super) fn new(pool: Arc<SessionPool>, scope: ComputerScope) -> Self {
        Self {
            pool,
            scope,
            state: AsyncMutex::new(LeaseState::Untouched),
            committed: AtomicBool::new(false),
        }
    }

    /// Records that the response was stored: the session is kept as its own when the lease is released.
    pub(super) fn mark_committed(&self) {
        self.committed.store(true, Ordering::Relaxed);
    }

    pub(crate) fn scope(&self) -> &ComputerScope {
        &self.scope
    }

    /// The response's session, taken from the pool or opened on first use. Calls of one response are serialized.
    ///
    /// # Errors
    /// [`SessionOpenError`] when a new session cannot be opened.
    pub(crate) async fn acquire(&self) -> Result<LeasedSession<'_>, SessionOpenError> {
        let mut guard = self.state.lock().await;
        let (session, origin) = match std::mem::replace(&mut *guard, LeaseState::Lost) {
            LeaseState::Held(pooled) if pooled.session.is_reusable() && !self.pool.is_expired(&pooled.session) => {
                (pooled, SessionOrigin::Continued)
            }
            // Past its lifetime, or broken between calls (the page crashed, the watcher was lost): closed before its
            // replacement is opened, so it does not count against the bound.
            LeaseState::Held(expired) => {
                drop(expired);
                (self.pool.open().await?, SessionOrigin::Replaced)
            }
            LeaseState::Untouched => {
                let mut keys = vec![self.scope.response_id.as_str()];
                keys.extend(self.scope.predecessor.as_deref());
                match self.pool.take(&keys, self.scope.predecessor.as_deref()) {
                    Some(pooled) => (pooled, SessionOrigin::Continued),
                    None if self.scope.predecessor.is_some() => (self.pool.open().await?, SessionOrigin::Replaced),
                    None => (self.pool.open().await?, SessionOrigin::Opened),
                }
            }
            LeaseState::Lost => (self.pool.open().await?, SessionOrigin::Replaced),
        };
        Ok(LeasedSession {
            guard,
            session: Some(session),
            origin,
        })
    }
}

impl Drop for ComputerLease {
    fn drop(&mut self) {
        let committed = self.committed.load(Ordering::Relaxed);
        match std::mem::replace(self.state.get_mut(), LeaseState::Lost) {
            LeaseState::Held(session) if self.scope.keep => {
                let provisional_from = (!committed).then(|| self.scope.predecessor.clone()).flatten();
                self.pool.put(&self.scope.response_id, session, provisional_from);
            }
            // A stored response that never used the browser continues its predecessor's session.
            LeaseState::Untouched if committed => {
                self.pool
                    .confirm(&self.scope.response_id, self.scope.predecessor.as_deref());
            }
            LeaseState::Held(_) | LeaseState::Untouched | LeaseState::Lost => {}
        }
    }
}

/// A request's hold on its response's browser session, kept in the request's context until the request ends. The
/// session is released only then, after the response was stored or not, so a concurrent continuation of the same
/// predecessor can neither take it while the response is being stored nor find it stranded when storing fails.
#[derive(Default)]
pub struct ComputerSessionHold(Option<Arc<ComputerLease>>);

impl ComputerSessionHold {
    pub(crate) const fn new(lease: Arc<ComputerLease>) -> Self {
        Self(Some(lease))
    }

    pub(crate) const fn is_held(&self) -> bool {
        self.0.is_some()
    }
}

impl fmt::Debug for ComputerSessionHold {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ComputerSessionHold")
            .field("held", &self.is_held())
            .finish()
    }
}
