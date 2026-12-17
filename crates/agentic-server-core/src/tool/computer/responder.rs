//! How a connection task answers what the browser does on its own: each paused request is continued or refused by
//! the URL policy, each frame or worker runs only once request interception is on in it, and a popup page is closed.
//! A session's connection answers for its page and the frames and workers the page starts; the pool's one watcher
//! connection answers for every new page and shared or service worker of the browser.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};

use serde::Deserialize;

use super::browser_events::{BrowserEvents, OwnedContexts, PageIdentity, UrlPolicy};
use super::cdp::{CdpCommand, Incoming, MessageIds, encode};
use super::commands::{
    CloseTarget, ContinueRequest, DetachFromTarget, FailRequest, FetchEnable, HandleJavaScriptDialog,
    RunIfWaitingForDebugger, SetAutoAttach,
};

/// Targets held until the browser confirms interception in them. Past this, a new target stays held.
const MAX_HELD: usize = 64;

#[derive(Deserialize)]
struct RequestPaused {
    #[serde(rename = "requestId")]
    request_id: String,
    request: PausedRequest,
}

#[derive(Deserialize)]
struct PausedRequest {
    url: String,
}

#[derive(Deserialize)]
struct AttachedToTarget {
    #[serde(rename = "sessionId")]
    session_id: String,
    #[serde(rename = "waitingForDebugger", default)]
    waiting_for_debugger: bool,
    #[serde(rename = "targetInfo")]
    target_info: TargetInfo,
}

#[derive(Deserialize)]
struct TargetInfo {
    #[serde(rename = "targetId")]
    target_id: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "browserContextId")]
    browser_context_id: Option<String>,
}

#[derive(Deserialize)]
struct DialogOpening {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct DetachedFromTarget {
    #[serde(rename = "sessionId")]
    session_id: String,
}

/// What the connection task needs to answer the browser's events itself.
pub(super) struct Responder {
    policy: UrlPolicy,
    /// The connection's own events: a session's report and liveness, or the watcher's liveness.
    pub(super) events: Arc<BrowserEvents>,
    ids: MessageIds,
    role: Role,
    /// Targets waiting for the reply to the `Fetch.enable` sent to them, by that command's id.
    held: HashMap<u64, Held>,
    /// Targets every request of which is refused, by session id: a popup being closed, since Chrome ends its
    /// interception before its script, and a service worker, which could otherwise answer a page's or worker's
    /// requests itself. Refusing a service worker's own script also keeps it from registering.
    refused: HashSet<String>,
}

/// Which targets a connection answers for.
enum Role {
    /// A session's connection: its page, and the frames and workers the page starts.
    Session { identity: Arc<PageIdentity> },
    /// The pool's one browser-level connection: every new page, shared worker, and service worker of the browser.
    /// Chrome lets the first client that holds a new target decide when it runs, so one connection holds them all
    /// and no session can release another's popup or worker before its interception is on.
    Watcher {
        contexts: Arc<OwnedContexts>,
        /// The session each target this connection holds belongs to, by the target's session id.
        owners: HashMap<String, Weak<BrowserEvents>>,
    },
}

/// A target held before it runs, until the browser confirms that its requests are intercepted.
struct Held {
    session_id: String,
    then: AfterInterception,
}

enum AfterInterception {
    /// A frame or worker: it runs if it is waiting, and stays held if interception could not be turned on.
    Run { waiting: bool },
    /// A popup: it runs, since the page that opened it waits on it, and is closed; without interception it is closed
    /// held.
    RunAndClose { target_id: String },
}

impl Responder {
    /// The responder of a session's connection.
    pub(super) fn session(
        policy: UrlPolicy,
        events: Arc<BrowserEvents>,
        identity: Arc<PageIdentity>,
        ids: MessageIds,
    ) -> Self {
        Self::new(policy, events, ids, Role::Session { identity })
    }

    /// The responder of the pool's browser-level connection.
    pub(super) fn watcher(
        policy: UrlPolicy,
        events: Arc<BrowserEvents>,
        contexts: Arc<OwnedContexts>,
        ids: MessageIds,
    ) -> Self {
        let role = Role::Watcher {
            contexts,
            owners: HashMap::new(),
        };
        Self::new(policy, events, ids, role)
    }

    fn new(policy: UrlPolicy, events: Arc<BrowserEvents>, ids: MessageIds, role: Role) -> Self {
        Self {
            policy,
            events,
            ids,
            role,
            held: HashMap::new(),
            refused: HashSet::new(),
        }
    }

    /// The session a target's events are reported to.
    fn owner(&self, session_id: Option<&str>) -> Option<Arc<BrowserEvents>> {
        match &self.role {
            Role::Session { .. } => Some(Arc::clone(&self.events)),
            Role::Watcher { owners, .. } => session_id
                .and_then(|session_id| owners.get(session_id))
                .and_then(Weak::upgrade),
        }
    }

    /// The connection ended: its session, or every session the watcher guarded, can no longer be used.
    pub(super) fn closed(&self) {
        self.events.mark_closed();
        if let Role::Watcher { contexts, .. } = &self.role {
            contexts.close_all();
        }
    }

    /// The commands the task sends in answer to one browser event.
    pub(super) fn answer(&mut self, incoming: &Incoming) -> Vec<String> {
        let session_id = incoming.session_id.as_deref();
        let replies = match incoming.method.as_deref() {
            Some("Fetch.requestPaused") => {
                let Ok(paused) = RequestPaused::deserialize(&incoming.params) else {
                    return Vec::new();
                };
                let request_id = paused.request_id.as_str();
                let allowed = self.policy.allows(&paused.request.url);
                if allowed && !session_id.is_some_and(|session_id| self.refused.contains(session_id)) {
                    vec![ContinueRequest { request_id }.encode(self.ids.next(), session_id)]
                } else {
                    if !allowed && let Some(owner) = self.owner(session_id) {
                        owner.record_blocked(&paused.request.url);
                    }
                    let refusal = FailRequest {
                        request_id,
                        error_reason: "BlockedByClient",
                    };
                    vec![refusal.encode(self.ids.next(), session_id)]
                }
            }
            Some("Target.attachedToTarget") => {
                // A target this task cannot read stays held: it never runs, rather than run unfiltered.
                let Ok(attached) = AttachedToTarget::deserialize(&incoming.params) else {
                    return Vec::new();
                };
                self.attached(session_id, &attached)
            }
            // A dialog blocks the page until it is answered, and no action can answer it. An alert or a
            // leave-page prompt is accepted; a confirm or a text prompt is cancelled.
            Some("Page.javascriptDialogOpening") => {
                let Ok(dialog) = DialogOpening::deserialize(&incoming.params) else {
                    return Vec::new();
                };
                if let Some(owner) = self.owner(session_id) {
                    owner.record_dialog(&dialog.kind, &dialog.message);
                }
                let accept = matches!(dialog.kind.as_str(), "alert" | "beforeunload");
                vec![HandleJavaScriptDialog { accept }.encode(self.ids.next(), session_id)]
            }
            Some("Target.detachedFromTarget") => {
                if let Ok(detached) = DetachedFromTarget::deserialize(&incoming.params) {
                    self.refused.remove(&detached.session_id);
                    match &mut self.role {
                        Role::Session { identity } if identity.is_page_session(&detached.session_id) => {
                            self.events.mark_page_gone();
                        }
                        Role::Session { .. } => {}
                        Role::Watcher { owners, .. } => {
                            owners.remove(&detached.session_id);
                        }
                    }
                }
                Vec::new()
            }
            Some("Inspector.targetCrashed") => {
                if let Role::Session { identity } = &self.role
                    && session_id.is_some_and(|session_id| identity.is_page_session(session_id))
                {
                    self.events.mark_page_gone();
                }
                Vec::new()
            }
            _ => Vec::new(),
        };
        replies.into_iter().flatten().collect()
    }

    /// The commands the task sends once the browser answered one of its own commands: a held target whose
    /// interception is confirmed is let run.
    pub(super) fn answered(&mut self, id: u64, succeeded: bool) -> Vec<String> {
        let Some(Held { session_id, then }) = self.held.remove(&id) else {
            return Vec::new();
        };
        let child = Some(session_id.as_str());
        let replies = match (then, succeeded) {
            (AfterInterception::Run { waiting: true }, true) => {
                vec![RunIfWaitingForDebugger {}.encode(self.ids.next(), child)]
            }
            (AfterInterception::Run { .. }, _) => Vec::new(),
            (AfterInterception::RunAndClose { target_id }, true) => vec![
                RunIfWaitingForDebugger {}.encode(self.ids.next(), child),
                CloseTarget { target_id: &target_id }.encode(self.ids.next(), None),
            ],
            (AfterInterception::RunAndClose { target_id }, false) => {
                vec![CloseTarget { target_id: &target_id }.encode(self.ids.next(), None)]
            }
        };
        replies.into_iter().flatten().collect()
    }

    /// Sends `Fetch.enable` to a held target and records what follows its reply. With too many targets already
    /// waiting, nothing is sent and the target stays held.
    fn intercept(&mut self, session_id: &str, then: AfterInterception) -> Option<String> {
        if self.held.len() >= MAX_HELD {
            return None;
        }
        let id = self.ids.next();
        let command = FetchEnable::all().encode(id, Some(session_id))?;
        self.held.insert(
            id,
            Held {
                session_id: session_id.to_owned(),
                then,
            },
        );
        Some(command)
    }

    /// A frame or worker held before it runs: it runs once its requests are intercepted, and watches its own
    /// children. A service worker runs too, but every request it makes is refused.
    fn hold_until_intercepted(&mut self, child: &str, kind: &str, waiting: bool) -> Vec<Option<String>> {
        let watch = SetAutoAttach::held().encode(self.ids.next(), Some(child));
        // A dedicated worker has no `Fetch` domain (Chrome answers "'Fetch.enable' wasn't found"): its requests are
        // paused by its page's interception, so it watches its children and runs.
        if kind == "worker" {
            let run = waiting.then(|| RunIfWaitingForDebugger {}.encode(self.ids.next(), Some(child)));
            return vec![watch, run.flatten()];
        }
        if kind == "service_worker" {
            self.refused.insert(child.to_owned());
        }
        vec![self.intercept(child, AfterInterception::Run { waiting }), watch]
    }

    /// A target that is not this connection's to hold: it runs if it waits, and this connection lets go of it.
    fn release(&self, attached: &AttachedToTarget) -> Vec<Option<String>> {
        let child = Some(attached.session_id.as_str());
        let mut replies = Vec::new();
        if attached.waiting_for_debugger {
            replies.push(RunIfWaitingForDebugger {}.encode(self.ids.next(), child));
        }
        replies.push(
            DetachFromTarget {
                session_id: &attached.session_id,
            }
            .encode(self.ids.next(), None),
        );
        replies
    }

    /// A target attached and held before it runs. On a page's, frame's, or worker's session it is that target's
    /// frame or worker, which runs once intercepted. On the browser session a session's connection sees only its
    /// own page, which it attached itself; the watcher sees every new page and shared or service worker: a popup of
    /// a session's context is intercepted, run, and closed, a worker is intercepted before it runs, and a session's
    /// own page or any other client's target is let run and released.
    fn attached(&mut self, parent: Option<&str>, attached: &AttachedToTarget) -> Vec<Option<String>> {
        let child = attached.session_id.as_str();
        let info = &attached.target_info;
        let waiting = attached.waiting_for_debugger;
        if let Some(parent) = parent {
            if let Role::Watcher { owners, .. } = &mut self.role
                && let Some(owner) = owners.get(parent).cloned()
            {
                owners.insert(child.to_owned(), owner);
            }
            return self.hold_until_intercepted(child, &info.kind, waiting);
        }
        let Role::Watcher { contexts, owners } = &mut self.role else {
            return Vec::new();
        };
        let is_page = info.kind == "page";
        let Some(claim) = contexts.claim(info.browser_context_id.as_deref(), is_page) else {
            return self.release(attached);
        };
        if claim.first_page {
            // The page the session created: the session attaches it itself.
            return self.release(attached);
        }
        owners.insert(child.to_owned(), Arc::downgrade(&claim.owner));
        // A shared worker is closed as soon as it is reported. Chrome does not hold it, so interception could only
        // follow its first requests, and its paused requests would carry their bodies to this connection, which every
        // session shares: a page could post one too large for the connection and retire every session.
        if info.kind == "shared_worker" {
            return vec![
                CloseTarget {
                    target_id: &info.target_id,
                }
                .encode(self.ids.next(), None),
            ];
        }
        if !is_page {
            return self.hold_until_intercepted(child, &info.kind, waiting);
        }
        claim.owner.record_popup_closed();
        self.refused.insert(child.to_owned());
        let target_id = info.target_id.clone();
        match self.intercept(child, AfterInterception::RunAndClose { target_id }) {
            Some(enable) => vec![Some(enable)],
            None => vec![
                CloseTarget {
                    target_id: &info.target_id,
                }
                .encode(self.ids.next(), None),
            ],
        }
    }
}

/// A command the connection task encodes for itself; its reply is not awaited.
trait ErasedCommand {
    fn encode(&self, id: u64, session_id: Option<&str>) -> Option<String>;
}

impl<C: CdpCommand> ErasedCommand for C {
    fn encode(&self, id: u64, session_id: Option<&str>) -> Option<String> {
        encode(id, C::METHOD, session_id, self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::computer::browser_events::BrowserReport;
    use serde_json::Value;
    use std::sync::atomic::AtomicU64;

    fn policy() -> UrlPolicy {
        UrlPolicy::new(&["example.com".to_owned()], &[])
    }

    /// A session's responder.
    fn responder() -> Responder {
        Responder::session(
            policy(),
            Arc::new(BrowserEvents::default()),
            Arc::new(PageIdentity::default()),
            MessageIds::default(),
        )
    }

    /// The watcher's responder, with one session owning context `ctx`; returns that session's events too.
    fn watcher() -> (Responder, Arc<BrowserEvents>) {
        let contexts = Arc::new(OwnedContexts::default());
        contexts.watched();
        let owner = Arc::new(BrowserEvents::default());
        contexts.register("ctx".to_owned(), &owner);
        let watcher = Responder::watcher(
            policy(),
            Arc::new(BrowserEvents::default()),
            contexts,
            MessageIds::default(),
        );
        (watcher, owner)
    }

    /// The id of the `Fetch.enable` among `replies`.
    fn enable_id(replies: &[String]) -> u64 {
        replies
            .iter()
            .map(|reply| serde_json::from_str::<Value>(reply).unwrap())
            .find(|reply| reply["method"] == "Fetch.enable")
            .and_then(|reply| reply["id"].as_u64())
            .expect("a Fetch.enable")
    }

    fn incoming(message: Value) -> Incoming {
        serde_json::from_value(message).unwrap()
    }

    fn methods(replies: &[String]) -> Vec<String> {
        replies
            .iter()
            .map(|reply| {
                serde_json::from_str::<Value>(reply).unwrap()["method"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn a_paused_request_is_continued_or_refused_by_the_policy() {
        let mut responder = responder();
        let paused = |url: &str| {
            incoming(serde_json::json!({
                "method": "Fetch.requestPaused", "sessionId": "page",
                "params": {"requestId": "r1", "request": {"url": url}}
            }))
        };
        let allowed = responder.answer(&paused("https://example.com/"));
        assert_eq!(methods(&allowed), ["Fetch.continueRequest"]);
        assert!(allowed[0].contains("\"sessionId\":\"page\""));
        let refused = responder.answer(&paused("https://evil.test/x"));
        assert_eq!(methods(&refused), ["Fetch.failRequest"]);
        assert!(refused[0].contains("BlockedByClient"));
        assert_eq!(
            responder.events.take(),
            BrowserReport {
                blocked_hosts: vec!["evil.test".to_owned()],
                popups_closed: 0,
                dialogs: Vec::new(),
            }
        );
        assert_eq!(responder.events.take(), BrowserReport::default());
    }

    #[test]
    fn the_tasks_own_commands_use_ids_the_browser_accepts() {
        let mut responder = responder();
        let paused = incoming(serde_json::json!({
            "method": "Fetch.requestPaused", "sessionId": "page",
            "params": {"requestId": "r1", "request": {"url": "https://example.com/"}}
        }));
        let reply = responder.answer(&paused);
        let id = serde_json::from_str::<Value>(&reply[0]).unwrap()["id"]
            .as_u64()
            .unwrap();
        assert!((1..=2_147_483_647).contains(&id), "a 32-bit protocol id, not {id}");
        let wrapping = MessageIds(Arc::new(AtomicU64::new(2_147_483_646)));
        assert_eq!((wrapping.next(), wrapping.next()), (2_147_483_647, 1));
    }

    /// A new page the browser session auto-attached, held before it runs.
    fn new_page(target: &str, context: &str) -> Incoming {
        incoming(serde_json::json!({
            "method": "Target.attachedToTarget",
            "params": {"sessionId": format!("s-{target}"), "waitingForDebugger": true,
                "targetInfo": {"targetId": target, "type": "page", "browserContextId": context}}
        }))
    }

    #[test]
    fn the_watcher_lets_a_sessions_own_page_run_and_closes_its_popups_once_intercepted() {
        let (mut watcher, owner) = watcher();
        assert_eq!(
            methods(&watcher.answer(&new_page("own-page", "ctx"))),
            ["Runtime.runIfWaitingForDebugger", "Target.detachFromTarget"],
            "the context's first page is the session's own, which the session attaches itself"
        );
        let held = watcher.answer(&new_page("popup", "ctx"));
        assert_eq!(
            methods(&held),
            ["Fetch.enable"],
            "the popup stays held until interception is confirmed"
        );
        assert_eq!(
            methods(&watcher.answered(enable_id(&held), true)),
            ["Runtime.runIfWaitingForDebugger", "Target.closeTarget"]
        );
        // A popup being closed loads nothing, even from an allowed host: its script could run as it closes.
        let paused = incoming(serde_json::json!({
            "method": "Fetch.requestPaused", "sessionId": "s-popup",
            "params": {"requestId": "r1", "request": {"url": "https://example.com/next"}}
        }));
        assert_eq!(methods(&watcher.answer(&paused)), ["Fetch.failRequest"]);
        // Without interception the popup is closed without running.
        let held = watcher.answer(&new_page("popup-2", "ctx"));
        assert_eq!(
            methods(&watcher.answered(enable_id(&held), false)),
            ["Target.closeTarget"]
        );
        let report = owner.take();
        assert_eq!(report.popups_closed, 2, "reported to the session that owns the context");
        assert!(
            report.blocked_hosts.is_empty(),
            "an allowed host is not reported as blocked"
        );
        // Another client's page runs, and the watcher lets go of it.
        assert_eq!(
            methods(&watcher.answer(&new_page("other-page", "other-ctx"))),
            ["Runtime.runIfWaitingForDebugger", "Target.detachFromTarget"]
        );
    }

    #[test]
    fn a_sessions_connection_holds_nothing_at_the_browser_level() {
        let mut responder = responder();
        assert!(responder.answer(&new_page("page", "ctx")).is_empty());
    }

    #[test]
    fn an_attached_frame_runs_only_once_its_interception_is_confirmed() {
        let mut responder = responder();
        let frame = |session: &str| {
            incoming(serde_json::json!({
                "method": "Target.attachedToTarget", "sessionId": "page",
                "params": {"sessionId": session, "waitingForDebugger": true,
                    "targetInfo": {"targetId": session, "type": "iframe"}}
            }))
        };
        let held = responder.answer(&frame("frame"));
        assert_eq!(methods(&held), ["Fetch.enable", "Target.setAutoAttach"]);
        assert!(held.iter().all(|reply| reply.contains("\"sessionId\":\"frame\"")));
        let released = responder.answered(enable_id(&held), true);
        assert_eq!(methods(&released), ["Runtime.runIfWaitingForDebugger"]);
        assert!(released[0].contains("\"sessionId\":\"frame\""));
        assert!(
            responder.answered(enable_id(&held), true).is_empty(),
            "a target is released once"
        );
        // A frame whose interception the browser refused never runs.
        let refused = responder.answer(&frame("frame-2"));
        assert!(responder.answered(enable_id(&refused), false).is_empty());
    }

    #[test]
    fn the_watcher_closes_a_shared_worker_and_intercepts_a_service_worker() {
        let (mut watcher, owner) = watcher();
        let worker = |kind: &str, context: &str| {
            incoming(serde_json::json!({
                "method": "Target.attachedToTarget",
                "params": {"sessionId": format!("s-{kind}-{context}"), "waitingForDebugger": true,
                    "targetInfo": {"targetId": kind, "type": kind, "browserContextId": context}}
            }))
        };
        // Nothing a page controls reaches the shared connection through a shared worker: it is closed at once.
        assert_eq!(
            methods(&watcher.answer(&worker("shared_worker", "ctx"))),
            ["Target.closeTarget"]
        );
        let held = watcher.answer(&worker("service_worker", "ctx"));
        assert_eq!(methods(&held), ["Fetch.enable", "Target.setAutoAttach"]);
        assert_eq!(
            methods(&watcher.answered(enable_id(&held), true)),
            ["Runtime.runIfWaitingForDebugger"]
        );
        for kind in ["shared_worker", "service_worker"] {
            assert_eq!(
                methods(&watcher.answer(&worker(kind, "other-ctx"))),
                ["Runtime.runIfWaitingForDebugger", "Target.detachFromTarget"],
                "another client's {kind} is not the gateway's"
            );
        }
        let refused = watcher.answer(&incoming(serde_json::json!({
            "method": "Fetch.requestPaused", "sessionId": "s-service_worker-ctx",
            "params": {"requestId": "r1", "request": {"url": "https://evil.test/x"}}
        })));
        assert_eq!(methods(&refused), ["Fetch.failRequest"]);
        assert_eq!(owner.take().blocked_hosts, ["evil.test"]);
    }

    #[test]
    fn a_closed_watcher_retires_the_sessions_it_guarded() {
        let (watcher, owner) = watcher();
        assert!(!owner.is_broken());
        watcher.closed();
        assert!(owner.is_broken(), "their popups and workers would run unfiltered");
    }

    #[test]
    fn a_dedicated_worker_runs_at_once_and_a_service_worker_loads_nothing() {
        let mut responder = responder();
        let child = |kind: &str| {
            incoming(serde_json::json!({
                "method": "Target.attachedToTarget", "sessionId": "page",
                "params": {"sessionId": kind, "waitingForDebugger": true,
                    "targetInfo": {"targetId": kind, "type": kind}}
            }))
        };
        // Its requests are paused through the page, and it has no Fetch domain to enable.
        assert_eq!(
            methods(&responder.answer(&child("worker"))),
            ["Target.setAutoAttach", "Runtime.runIfWaitingForDebugger"]
        );
        let held = responder.answer(&child("service_worker"));
        assert_eq!(methods(&held), ["Fetch.enable", "Target.setAutoAttach"]);
        responder.answered(enable_id(&held), true);
        let paused = |session: &str| {
            incoming(serde_json::json!({
                "method": "Fetch.requestPaused", "sessionId": session,
                "params": {"requestId": "r1", "request": {"url": "https://example.com/sw.js"}}
            }))
        };
        assert_eq!(
            methods(&responder.answer(&paused("service_worker"))),
            ["Fetch.failRequest"],
            "even its own script on an allowed host: it never registers"
        );
        assert_eq!(methods(&responder.answer(&paused("page"))), ["Fetch.continueRequest"]);
        assert!(responder.events.take().blocked_hosts.is_empty());
    }

    #[test]
    fn a_target_the_task_cannot_read_stays_held() {
        let mut responder = responder();
        let unreadable = incoming(serde_json::json!({
            "method": "Target.attachedToTarget", "sessionId": "page",
            "params": {"sessionId": "child", "waitingForDebugger": true}
        }));
        assert!(responder.answer(&unreadable).is_empty());
    }

    #[test]
    fn a_crashed_or_detached_page_retires_the_session() {
        let identity = Arc::new(PageIdentity::default());
        identity.set_page_session("page".to_owned());
        let mut responder = Responder::session(
            policy(),
            Arc::new(BrowserEvents::default()),
            identity,
            MessageIds::default(),
        );
        let crash = |session: &str| {
            incoming(serde_json::json!({"method": "Inspector.targetCrashed", "sessionId": session, "params": {}}))
        };
        responder.answer(&crash("frame"));
        assert!(!responder.events.is_broken(), "a frame's crash is not the page's");
        responder.answer(&crash("page"));
        assert!(responder.events.is_broken());
    }

    #[test]
    fn a_dialog_is_answered_and_reported() {
        let mut responder = responder();
        let dialog = |kind: &str| {
            incoming(serde_json::json!({
                "method": "Page.javascriptDialogOpening", "sessionId": "page",
                "params": {"type": kind, "message": "Delete everything?", "url": "https://example.com/"}
            }))
        };
        for (kind, accept) in [
            ("confirm", false),
            ("alert", true),
            ("prompt", false),
            ("beforeunload", true),
        ] {
            let reply = responder.answer(&dialog(kind));
            let reply: Value = serde_json::from_str(&reply[0]).unwrap();
            assert_eq!(reply["method"], "Page.handleJavaScriptDialog");
            assert_eq!(reply["params"]["accept"], accept, "{kind}");
            assert_eq!(reply["sessionId"], "page");
        }
        assert_eq!(responder.events.take().dialogs.len(), 4);
    }
}
