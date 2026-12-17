//! One browser session: an isolated browser context with one page, driven over its own CDP connection.

use std::time::{Duration, Instant};

use url::Url;

use super::browser_events::{BrowserReport, OwnedContexts, UrlPolicy};
use super::cdp::{CdpConnection, CdpEndpoint, CdpError};
use super::commands::{
    AttachToTarget, CaptureScreenshot, CreateBrowserContext, CreateTarget, Evaluate, FetchEnable, InspectorEnable,
    Navigate, PageEnable, SetAutoAttach, SetDeviceMetricsOverride, SetPrerenderingAllowed,
};
use super::input::audit_action;
use crate::types::io::ComputerAction;

/// After a batch, the page gets this long before its load state is checked.
const SETTLE_DELAY: Duration = Duration::from_millis(300);
/// How long the page may keep loading after a batch before the screenshot is taken anyway.
const MAX_SETTLE: Duration = Duration::from_secs(3);
/// How long after the action deadline the page may still settle.
const SETTLE_AFTER_DEADLINE: Duration = Duration::from_secs(5);
/// JPEG qualities tried in turn until the screenshot fits.
const SCREENSHOT_QUALITIES: [u32; 4] = [80, 60, 40, 20];

/// What a session needs to open and run, fixed by the operator's configuration.
#[derive(Clone)]
pub(crate) struct SessionSettings {
    pub(crate) endpoint: CdpEndpoint,
    pub(crate) policy: UrlPolicy,
    pub(crate) start_url: Option<Url>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) command_timeout: Duration,
    /// Largest screenshot, as base64, that the model may receive.
    pub(crate) max_screenshot_base64: usize,
}

/// Why an action did not run.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ActionError {
    #[error("point ({x}, {y}) is outside the {width}x{height} screen")]
    OutOfBounds { x: i64, y: i64, width: u32, height: u32 },
    #[error("unknown key {0:?}")]
    UnknownKey(String),
    #[error("{0:?} is not a modifier key")]
    NotModifier(String),
    #[error("the call ran out of time")]
    OutOfTime,
    #[error("scroll offset {0} is out of range")]
    ScrollOutOfRange(i64),
    #[error("a drag path needs at least two points")]
    ShortDrag,
    #[error(transparent)]
    Browser(#[from] CdpError),
}

/// A browser context and its page.
pub(crate) struct BrowserSession {
    pub(super) connection: CdpConnection,
    /// The page's flattened session id, which page commands carry.
    pub(super) page: String,
    pub(super) width: u32,
    pub(super) height: u32,
    opened_at: Instant,
    /// Set while a batch runs. A batch cancelled midway (timeout, client disconnect) or stopped by a browser error
    /// leaves it set, and its mouse buttons or modifier keys may still be down, so such a session is never handed to
    /// another call.
    busy: bool,
}

impl BrowserSession {
    /// Opens a context and its page at the configured start page.
    ///
    /// # Errors
    /// [`CdpError`] when the browser cannot be reached or refuses a setup command.
    pub(crate) async fn open(
        settings: &SessionSettings,
        client: &reqwest::Client,
        contexts: &OwnedContexts,
    ) -> Result<Self, CdpError> {
        let connection = CdpConnection::connect(
            &settings.endpoint,
            client,
            settings.policy.clone(),
            settings.command_timeout,
            None,
        )
        .await?;
        let context = connection
            .call(
                None,
                &CreateBrowserContext {
                    dispose_on_detach: true,
                },
            )
            .await?;
        // Registered before the page exists, so the pool's watcher holds the context's popups and workers for it.
        contexts.register(context.browser_context_id.clone(), &connection.events);
        let target = connection
            .call(
                None,
                &CreateTarget {
                    url: "about:blank",
                    browser_context_id: &context.browser_context_id,
                },
            )
            .await?;
        let attached = connection
            .call(
                None,
                &AttachToTarget {
                    target_id: &target.target_id,
                    flatten: true,
                },
            )
            .await?;
        connection.identity.set_page_session(attached.session_id.clone());
        let session = Self {
            connection,
            page: attached.session_id,
            width: settings.width,
            height: settings.height,
            opened_at: Instant::now(),
            busy: false,
        };
        let page = Some(session.page.as_str());
        session.connection.call(page, &FetchEnable::all()).await?;
        session.connection.call(page, &PageEnable {}).await?;
        session
            .connection
            .call(page, &SetPrerenderingAllowed { is_allowed: false })
            .await?;
        session.connection.call(page, &InspectorEnable {}).await?;
        session.connection.call(page, &SetAutoAttach::held()).await?;
        session
            .connection
            .call(
                page,
                &SetDeviceMetricsOverride {
                    width: settings.width,
                    height: settings.height,
                    device_scale_factor: 1,
                    mobile: false,
                },
            )
            .await?;
        if let Some(start_url) = &settings.start_url {
            session
                .connection
                .call(
                    page,
                    &Navigate {
                        url: start_url.as_str(),
                    },
                )
                .await?;
            session.settle().await;
        }
        Ok(session)
    }

    pub(crate) const fn opened_at(&self) -> Instant {
        self.opened_at
    }

    /// Whether the session may run another batch: its connection and page are alive and no batch was cut short.
    pub(crate) fn is_reusable(&self) -> bool {
        !self.busy && !self.connection.events.is_broken()
    }

    /// The browser's own events since the last report.
    pub(crate) fn take_report(&self) -> BrowserReport {
        self.connection.events.take()
    }

    /// Runs actions in order until one fails or `deadline` passes. Returns how many ran and the failure, if any;
    /// the page is then given time to settle.
    pub(crate) async fn run(
        &mut self,
        actions: &[ComputerAction],
        deadline: Instant,
    ) -> (usize, Option<(usize, ActionError)>) {
        self.busy = true;
        let mut ran = 0;
        let mut failure = None;
        let mut interrupted = false;
        for (index, action) in actions.iter().enumerate() {
            if Instant::now() >= deadline || self.connection.events.is_broken() {
                break;
            }
            let outcome = tokio::time::timeout_at(deadline.into(), self.perform(action))
                .await
                .unwrap_or_else(|_| {
                    // Cut off mid-action: a button or key may still be down, so the session is not reused.
                    interrupted = true;
                    Err(ActionError::OutOfTime)
                });
            audit_action(action, outcome.as_ref().err());
            match outcome {
                Ok(()) => ran += 1,
                Err(error) => {
                    // Every other error is found before the first input event; a browser error can come between a
                    // press and its release.
                    interrupted |= matches!(error, ActionError::Browser(_));
                    failure = Some((index, error));
                    break;
                }
            }
        }
        // The settle step is bounded too, so the report that follows still fits the call's time.
        let _ = tokio::time::timeout_at((deadline + SETTLE_AFTER_DEADLINE).into(), self.settle()).await;
        self.busy = interrupted;
        (ran, failure)
    }

    /// Gives a navigation or script started by the batch time to finish; never fails.
    async fn settle(&self) {
        if self.connection.events.is_broken() {
            return;
        }
        tokio::time::sleep(SETTLE_DELAY).await;
        let deadline = Instant::now() + MAX_SETTLE;
        while Instant::now() < deadline {
            let state = self
                .connection
                .call(
                    Some(&self.page),
                    &Evaluate {
                        expression: "document.readyState",
                        return_by_value: true,
                    },
                )
                .await;
            if matches!(&state, Ok(evaluated) if evaluated.result.value.as_ref().and_then(|value| value.as_str()) == Some("complete"))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// The page's address, for the model-facing report and the audit log.
    pub(crate) async fn current_url(&self) -> Option<String> {
        if self.connection.events.is_broken() {
            return None;
        }
        let evaluated = self
            .connection
            .call(
                Some(&self.page),
                &Evaluate {
                    expression: "location.href",
                    return_by_value: true,
                },
            )
            .await
            .ok()?;
        evaluated.result.value?.as_str().map(str::to_owned)
    }

    /// A JPEG of the page as base64, at the highest tried quality that fits `max_base64` bytes.
    ///
    /// # Errors
    /// [`CdpError`] when the capture fails, or [`CdpError::Protocol`] when no quality fits.
    pub(crate) async fn screenshot(&self, max_base64: usize) -> Result<String, CdpError> {
        if self.connection.events.is_broken() {
            return Err(CdpError::Unresponsive);
        }
        for quality in SCREENSHOT_QUALITIES {
            let captured = self
                .connection
                .call(
                    Some(&self.page),
                    &CaptureScreenshot {
                        format: "jpeg",
                        quality,
                    },
                )
                .await?;
            if captured.data.len() <= max_base64 {
                return Ok(captured.data);
            }
        }
        Err(CdpError::Protocol {
            method: "Page.captureScreenshot",
            message: format!("the screenshot does not fit in {max_base64} bytes"),
        })
    }

    /// Stops the connection; the browser disposes the context with it.
    pub(crate) async fn close(self) {
        self.connection.close().await;
    }
}
