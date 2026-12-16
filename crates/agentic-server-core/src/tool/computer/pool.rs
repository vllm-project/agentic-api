//! Browser sessions kept between responses, and the lease one response holds on its session.
//!
//! A session follows its response lineage: when a response ends, its session is kept under that response's id, and
//! the first response that continues it (by `previous_response_id`, a conversation, or a WebSocket session parent)
//! takes it. A second continuation of the same parent, a fork, finds nothing and opens a new browser, so two
//! lineages never share one. One more connection, the watcher, holds the browser's new pages and workers for every
//! session, since the first client that holds a new target decides when it runs. Sessions live in this process only: a continuation served by another replica opens a
//! new one. The pool is bounded; it closes idle sessions after the idle timeout and every session at its maximum
//! lifetime.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::browser_events::OwnedContexts;
use super::cdp::{CdpConnection, CdpError};
use super::commands::SetAutoAttach;
use super::lease::{ComputerLease, ComputerScope};
use super::session::{BrowserSession, SessionSettings};
use crate::config::ComputerConfig;

/// How often idle and expired sessions are looked for.
const REAP_INTERVAL: Duration = Duration::from_secs(15);

/// Why no session could be provided.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PoolError {
    #[error("all {0} browser sessions are in use; try again later")]
    Full(usize),
    #[error("the gateway is shutting down")]
    Closed,
}

/// The bounded set of open browser sessions.
pub(crate) struct SessionPool {
    settings: SessionSettings,
    client: Arc<reqwest::Client>,
    max_sessions: usize,
    idle_timeout: Duration,
    max_lifetime: Duration,
    state: Mutex<PoolState>,
    /// The live lease of each response, so a registry rebuilt within one response shares its session.
    leases: Mutex<HashMap<String, Weak<ComputerLease>>>,
    /// The contexts of the open sessions, which the watcher holds new targets for.
    contexts: Arc<OwnedContexts>,
    /// The one connection that watches the browser for new pages and workers, opened with the first session.
    watcher: AsyncMutex<Option<CdpConnection>>,
    reaper: Mutex<Option<JoinHandle<()>>>,
    shutdown: CancellationToken,
}

#[derive(Default)]
struct PoolState {
    idle: HashMap<String, IdleSession>,
    /// Sessions open now, idle or leased; never more than `max_sessions`.
    open: usize,
    closed: bool,
}

struct IdleSession {
    session: PooledSession,
    since: Instant,
    /// The predecessor this session was taken from, while the response it is kept under is not yet stored: if that
    /// response fails, nothing can continue it, so a retry against the predecessor takes the session back.
    provisional_from: Option<String>,
}

/// A session counted against the pool's bound until it is dropped.
pub(crate) struct PooledSession {
    pub(crate) session: BrowserSession,
    slot: SessionSlot,
}

/// One unit of the pool's bound; returned when dropped.
struct SessionSlot {
    pool: Weak<SessionPool>,
}

impl Drop for SessionSlot {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            let mut state = pool.lock_state();
            state.open = state.open.saturating_sub(1);
        }
    }
}

impl SessionPool {
    pub(crate) fn new(settings: SessionSettings, config: &ComputerConfig, client: Arc<reqwest::Client>) -> Arc<Self> {
        Arc::new(Self {
            settings,
            client,
            max_sessions: config.max_sessions.get(),
            idle_timeout: config.idle_timeout,
            max_lifetime: config.max_session_lifetime,
            state: Mutex::new(PoolState::default()),
            leases: Mutex::new(HashMap::new()),
            contexts: Arc::new(OwnedContexts::default()),
            watcher: AsyncMutex::new(None),
            reaper: Mutex::new(None),
            shutdown: CancellationToken::new(),
        })
    }

    fn lock_state(&self) -> MutexGuard<'_, PoolState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) const fn settings(&self) -> &SessionSettings {
        &self.settings
    }

    /// The lease of `scope`'s response, shared by every registry built for it while one is alive.
    pub(crate) fn lease(self: &Arc<Self>, scope: ComputerScope) -> Arc<ComputerLease> {
        let mut leases = self.leases.lock().unwrap_or_else(PoisonError::into_inner);
        leases.retain(|_, lease| lease.strong_count() > 0);
        if let Some(lease) = leases.get(&scope.response_id).and_then(Weak::upgrade) {
            return lease;
        }
        let lease = Arc::new(ComputerLease::new(Arc::clone(self), scope));
        leases.insert(lease.scope().response_id.clone(), Arc::downgrade(&lease));
        lease
    }

    /// Removes and returns the first live session kept under one of `keys`, or else one taken provisionally from
    /// `predecessor` by a response that was never stored.
    pub(super) fn take(&self, keys: &[&str], predecessor: Option<&str>) -> Option<PooledSession> {
        let mut expired = Vec::new();
        let mut state = self.lock_state();
        let reclaimable = predecessor.and_then(|predecessor| {
            state
                .idle
                .iter()
                .find(|(_, idle)| idle.provisional_from.as_deref() == Some(predecessor))
                .map(|(key, _)| key.clone())
        });
        let mut found = None;
        for key in keys.iter().copied().chain(reclaimable.as_deref()) {
            let Some(idle) = state.idle.remove(key) else {
                continue;
            };
            if self.is_expired(&idle.session.session) || !idle.session.session.is_reusable() {
                expired.push(idle);
                continue;
            }
            found = Some(idle.session);
            break;
        }
        drop(state);
        drop(expired);
        found
    }

    /// Reserves room for a new session, closing the longest-idle one when the pool is full.
    fn reserve(self: &Arc<Self>) -> Result<SessionSlot, PoolError> {
        let mut state = self.lock_state();
        if state.closed {
            return Err(PoolError::Closed);
        }
        let mut evicted = None;
        if state.open >= self.max_sessions {
            let oldest = state
                .idle
                .iter()
                .min_by_key(|(_, idle)| idle.since)
                .map(|(key, _)| key.clone());
            evicted = oldest.and_then(|key| state.idle.remove(&key));
            if evicted.is_none() {
                return Err(PoolError::Full(self.max_sessions));
            }
            // The evicted session's slot is returned when it drops below, after the lock is released.
        }
        state.open += 1;
        drop(state);
        drop(evicted);
        Ok(SessionSlot {
            pool: Arc::downgrade(self),
        })
    }

    /// Opens a new session within the pool's bound.
    pub(super) async fn open(self: &Arc<Self>) -> Result<PooledSession, SessionOpenError> {
        let slot = self.reserve()?;
        self.watch().await?;
        let session = BrowserSession::open(&self.settings, &self.client, &self.contexts).await?;
        Ok(PooledSession { session, slot })
    }

    /// Makes sure the watcher is connected and holds every new page and worker of the browser. A watcher that
    /// broke is replaced, and the sessions it guarded are retired with it. Once shutdown has begun none is connected,
    /// since shutdown may already have closed the last one.
    pub(super) async fn watch(&self) -> Result<(), CdpError> {
        let mut watcher = self.watcher.lock().await;
        if self.shutdown.is_cancelled() {
            return Err(CdpError::Closed);
        }
        if watcher.as_ref().is_some_and(|watcher| !watcher.events.is_broken()) {
            return Ok(());
        }
        if let Some(broken) = watcher.take() {
            self.contexts.close_all();
            broken.close().await;
        }
        let connection = CdpConnection::connect(
            &self.settings.endpoint,
            &self.client,
            self.settings.policy.clone(),
            self.settings.command_timeout,
            Some(Arc::clone(&self.contexts)),
        )
        .await?;
        connection.call(None, &SetAutoAttach::new_targets()).await?;
        self.contexts.watched();
        *watcher = Some(connection);
        Ok(())
    }

    /// Keeps a session for the response that continues `key`, unless it cannot be reused.
    pub(super) fn put(self: &Arc<Self>, key: &str, session: PooledSession, provisional_from: Option<String>) {
        if !session.session.is_reusable() || self.is_expired(&session.session) {
            return;
        }
        let mut state = self.lock_state();
        if state.closed {
            return;
        }
        let replaced = state.idle.insert(
            key.to_owned(),
            IdleSession {
                session,
                since: Instant::now(),
                provisional_from,
            },
        );
        drop(state);
        drop(replaced);
        self.ensure_reaper();
    }

    /// Records that `response_id` was stored, so it can be continued: the session it holds is confirmed as its own,
    /// or, for a response that did not use the browser, its predecessor's session is handed on to it.
    pub(crate) fn commit(&self, response_id: &str, predecessor: Option<&str>) {
        let lease = self
            .leases
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(response_id)
            .and_then(Weak::upgrade);
        if let Some(lease) = lease {
            // Still held by its request: the lease keeps or hands on the session as committed when it is released.
            lease.mark_committed();
            return;
        }
        self.confirm(response_id, predecessor);
    }

    /// Confirms the session kept under `response_id` as its own, or hands its predecessor's session on to it.
    pub(super) fn confirm(&self, response_id: &str, predecessor: Option<&str>) {
        let mut state = self.lock_state();
        if let Some(idle) = state.idle.get_mut(response_id) {
            idle.provisional_from = None;
            return;
        }
        if let Some(mut idle) = predecessor.and_then(|predecessor| state.idle.remove(predecessor)) {
            idle.since = Instant::now();
            idle.provisional_from = None;
            let replaced = state.idle.insert(response_id.to_owned(), idle);
            drop(state);
            drop(replaced);
        }
    }

    pub(super) fn is_expired(&self, session: &BrowserSession) -> bool {
        session.opened_at().elapsed() >= self.max_lifetime
    }

    /// Closes idle sessions past the idle timeout or their lifetime.
    pub(crate) fn reap(&self) {
        let mut state = self.lock_state();
        let expired_keys: Vec<String> = state
            .idle
            .iter()
            .filter(|(_, idle)| {
                idle.since.elapsed() >= self.idle_timeout
                    || self.is_expired(&idle.session.session)
                    || !idle.session.session.is_reusable()
            })
            .map(|(key, _)| key.clone())
            .collect();
        let closed: Vec<IdleSession> = expired_keys.iter().filter_map(|key| state.idle.remove(key)).collect();
        drop(state);
        drop(closed);
    }

    fn ensure_reaper(self: &Arc<Self>) {
        let mut reaper = self.reaper.lock().unwrap_or_else(PoisonError::into_inner);
        if reaper.as_ref().is_some_and(|task| !task.is_finished()) || self.shutdown.is_cancelled() {
            return;
        }
        let Ok(runtime) = Handle::try_current() else {
            return;
        };
        let pool = Arc::downgrade(self);
        let shutdown = self.shutdown.clone();
        *reaper = Some(runtime.spawn(async move {
            let mut interval = tokio::time::interval(REAP_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    _ = interval.tick() => {
                        let Some(pool) = pool.upgrade() else { break };
                        pool.reap();
                    }
                }
            }
        }));
    }

    /// Closes every session, idle or still leased, and the watcher, and stops the reaper.
    pub(crate) async fn shutdown(&self) {
        self.shutdown.cancel();
        // Sessions still leased are closed too: their responses end with the gateway.
        self.contexts.close_all();
        let idle: Vec<IdleSession> = {
            let mut state = self.lock_state();
            state.closed = true;
            state.idle.drain().map(|(_, idle)| idle).collect()
        };
        for idle in idle {
            let PooledSession { session, slot } = idle.session;
            session.close().await;
            drop(slot);
        }
        let reaper = self.reaper.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(reaper) = reaper {
            let _ = reaper.await;
        }
        let watcher = self.watcher.lock().await.take();
        if let Some(watcher) = watcher {
            watcher.close().await;
        }
    }

    #[cfg(test)]
    pub(crate) fn counts(&self) -> (usize, usize) {
        let state = self.lock_state();
        (state.idle.len(), state.open)
    }
}

/// Why a session could not be opened.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionOpenError {
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error(transparent)]
    Browser(#[from] CdpError),
}
