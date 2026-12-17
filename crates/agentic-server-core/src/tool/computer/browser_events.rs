//! What a session's browser did on its own, as the connection tasks record it: requests the URL policy refused,
//! popups closed, dialogs answered, and whether the session still works; and the identity the tasks need to tell a
//! session's own targets from others'.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use tokio_util::sync::{CancellationToken, WaitForCancellationFuture};
use url::Url;

use crate::tool::domain_policy::DomainFilter;

/// Refused request hosts kept for the next model-facing report.
const MAX_BLOCKED_HOSTS: usize = 16;
/// Dialogs kept for the next report, and the characters of each message kept.
const MAX_DIALOGS: usize = 4;
const MAX_DIALOG_CHARS: usize = 200;

/// Which URLs the browser may request: `http` and `https` only, on hosts the operator's domain lists admit.
#[derive(Debug, Clone)]
pub(crate) struct UrlPolicy {
    domains: DomainFilter,
}

impl UrlPolicy {
    pub(crate) fn new(allowed: &[String], blocked: &[String]) -> Self {
        Self {
            domains: DomainFilter::new(Some(allowed), Some(blocked)),
        }
    }

    pub(crate) fn allows(&self, url: &str) -> bool {
        Url::parse(url).is_ok_and(|parsed| matches!(parsed.scheme(), "http" | "https")) && self.domains.allows(url)
    }
}

/// What the browser did on its own since the last report (requests refused by the policy, popups closed, dialogs
/// answered), and whether the session still works.
#[derive(Debug, Default)]
pub(crate) struct BrowserEvents {
    blocked_hosts: Mutex<VecDeque<String>>,
    popups_closed: AtomicUsize,
    dialogs: Mutex<VecDeque<String>>,
    /// The page detached or crashed.
    page_gone: AtomicBool,
    unresponsive: AtomicBool,
    closed: AtomicBool,
    /// Fired when the session is retired from outside its connection: the connection task then closes its socket,
    /// and the browser disposes the session's context with it.
    retired: CancellationToken,
}

/// The browser's own events since the last report, taken by [`BrowserEvents::take`].
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct BrowserReport {
    pub(crate) blocked_hosts: Vec<String>,
    pub(crate) popups_closed: usize,
    /// JavaScript dialogs the browser answered, as `type: "message"`.
    pub(crate) dialogs: Vec<String>,
}

impl BrowserEvents {
    pub(super) fn record_blocked(&self, url: &str) {
        let host = Url::parse(url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_else(|| url.split(':').next().unwrap_or_default().to_owned());
        let mut hosts = self.blocked_hosts.lock().unwrap_or_else(PoisonError::into_inner);
        if hosts.contains(&host) {
            return;
        }
        if hosts.len() == MAX_BLOCKED_HOSTS {
            hosts.pop_front();
        }
        hosts.push_back(host);
    }

    pub(super) fn record_dialog(&self, kind: &str, message: &str) {
        let message: String = message.chars().take(MAX_DIALOG_CHARS).collect();
        let mut dialogs = self.dialogs.lock().unwrap_or_else(PoisonError::into_inner);
        if dialogs.len() == MAX_DIALOGS {
            dialogs.pop_front();
        }
        dialogs.push_back(format!("{kind}: {message:?}"));
    }

    /// The events since the last call, clearing them.
    pub(crate) fn take(&self) -> BrowserReport {
        let blocked_hosts = std::mem::take(&mut *self.blocked_hosts.lock().unwrap_or_else(PoisonError::into_inner));
        BrowserReport {
            blocked_hosts: blocked_hosts.into(),
            popups_closed: self.popups_closed.swap(0, Ordering::Relaxed),
            dialogs: std::mem::take(&mut *self.dialogs.lock().unwrap_or_else(PoisonError::into_inner)).into(),
        }
    }

    pub(super) fn record_popup_closed(&self) {
        self.popups_closed.fetch_add(1, Ordering::Relaxed);
    }

    /// Records that the session's page detached or crashed.
    pub(super) fn mark_page_gone(&self) {
        self.page_gone.store(true, Ordering::Relaxed);
    }

    /// Retires the session and closes its connection, so its page stops running.
    pub(crate) fn retire(&self) {
        self.mark_closed();
        self.retired.cancel();
    }

    /// Fires when the session is retired.
    pub(super) fn retired(&self) -> WaitForCancellationFuture<'_> {
        self.retired.cancelled()
    }

    pub(crate) fn mark_closed(&self) {
        self.closed.store(true, Ordering::Relaxed);
    }

    /// Records that a command got no answer in time: the page is hung, and the session is retired.
    pub(crate) fn mark_unresponsive(&self) {
        self.unresponsive.store(true, Ordering::Relaxed);
    }

    /// Whether the connection or the page is gone (detached or crashed), or a command timed out, so the session cannot be used again.
    pub(crate) fn is_broken(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
            || self.page_gone.load(Ordering::Relaxed)
            || self.unresponsive.load(Ordering::Relaxed)
    }
}

/// The session's page, which a session's connection task must recognize to notice the page detach or crash.
#[derive(Debug, Default)]
pub(crate) struct PageIdentity {
    page_session: Mutex<Option<String>>,
}

impl PageIdentity {
    pub(crate) fn set_page_session(&self, id: String) {
        *self.page_session.lock().unwrap_or_else(PoisonError::into_inner) = Some(id);
    }

    pub(super) fn is_page_session(&self, id: &str) -> bool {
        self.page_session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_deref()
            == Some(id)
    }
}

/// The browser contexts this gateway's sessions own, so the watcher can tell their new targets from any other
/// client's.
#[derive(Debug, Default)]
pub(crate) struct OwnedContexts {
    contexts: Mutex<HashMap<String, OwnedContext>>,
    /// Whether a watcher holds the browser's new targets now. A session registered while none does is retired at
    /// once: nothing would hold its popups and workers.
    watched: AtomicBool,
}

#[derive(Debug)]
struct OwnedContext {
    owner: Weak<BrowserEvents>,
    /// Whether the context's first page, the one its session created, was seen.
    page_seen: bool,
}

/// A new target of an owned context.
pub(super) struct Claim {
    pub(super) owner: Arc<BrowserEvents>,
    /// The context's first page: the session's own.
    pub(super) first_page: bool,
}

impl OwnedContexts {
    /// Records a session's context before its page is created; the entry ends with the session.
    pub(crate) fn register(&self, context: String, owner: &Arc<BrowserEvents>) {
        let mut contexts = self.contexts.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.watched.load(Ordering::Acquire) {
            owner.retire();
        }
        contexts.retain(|_, owned| owned.owner.strong_count() > 0);
        contexts.insert(
            context,
            OwnedContext {
                owner: Arc::downgrade(owner),
                page_seen: false,
            },
        );
    }

    pub(super) fn claim(&self, context: Option<&str>, is_page: bool) -> Option<Claim> {
        let mut contexts = self.contexts.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = contexts.get_mut(context?)?;
        let owner = entry.owner.upgrade()?;
        let first_page = is_page && !entry.page_seen;
        entry.page_seen |= is_page;
        Some(Claim { owner, first_page })
    }

    /// Records that a watcher now holds the browser's new targets.
    pub(crate) fn watched(&self) {
        self.watched.store(true, Ordering::Release);
    }

    /// Retires every session and closes its connection: without the watcher their popups and workers would run
    /// unfiltered.
    pub(crate) fn close_all(&self) {
        let contexts = self.contexts.lock().unwrap_or_else(PoisonError::into_inner);
        self.watched.store(false, Ordering::Release);
        for owner in contexts.values().filter_map(|owned| owned.owner.upgrade()) {
            owner.retire();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_registered_while_no_watcher_holds_new_targets_is_retired() {
        let contexts = OwnedContexts::default();
        let unwatched = Arc::new(BrowserEvents::default());
        contexts.register("a".to_owned(), &unwatched);
        assert!(unwatched.is_broken(), "nothing would hold its popups and workers");
        assert!(
            unwatched.retired.is_cancelled(),
            "its connection is closed, not only marked"
        );
        contexts.watched();
        let watched = Arc::new(BrowserEvents::default());
        contexts.register("b".to_owned(), &watched);
        assert!(!watched.is_broken());
        contexts.close_all();
        assert!(watched.is_broken());
        assert!(watched.retired.is_cancelled());
        let late = Arc::new(BrowserEvents::default());
        contexts.register("c".to_owned(), &late);
        assert!(late.is_broken(), "registered after the watcher ended");
    }

    #[test]
    fn the_url_policy_admits_only_allowed_http_hosts() {
        let policy = UrlPolicy::new(&["example.com".to_owned()], &["ads.example.com".to_owned()]);
        assert!(policy.allows("https://example.com/"));
        assert!(policy.allows("http://www.example.com/a?b"));
        assert!(!policy.allows("https://ads.example.com/x"));
        assert!(!policy.allows("https://evil.test/"));
        assert!(!policy.allows("ftp://example.com/file"));
        assert!(!policy.allows("file:///etc/passwd"));
        assert!(!policy.allows("not a url"));
    }
}
