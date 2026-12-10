use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::middleware;
use axum::serve::{ListenerExt as _, TapIo};
use http::HeaderValue;
use tokio::net::{TcpListener, TcpStream};
#[cfg(debug_assertions)]
use tokio::sync::oneshot;
use tokio::sync::{Notify, Semaphore, SemaphorePermit};
use tokio_util::sync::CancellationToken;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};

use agentic_core::executor::ExecutionContext;
use agentic_core::proxy::ProxyState;

use axum::extract::DefaultBodyLimit;

use crate::auth::api_key::require_api_key;
use crate::auth::{OidcAuthenticator, require_oidc};
use crate::handler::keep_alive;
use crate::rate_limit::{RateLimitConfig, RateLimiter, enforce_rate_limit};
use crate::server::DirectInferenceStatus;
use crate::server::direct::unsupported_endpoint;
use crate::telemetry::http::{HttpMetrics, track_request};
use crate::telemetry::websocket::WebSocketMetrics;

mod api_routes;
pub(crate) use api_routes::{
    documented_file_search_routes, documented_model_wildcard_routes, documented_protected_routes,
    documented_public_routes, documented_retrieval_routes, documented_upstream_routes,
};

/// Default ceiling on serialized inbound request bytes for HTTP bodies and
/// WebSocket messages.
pub const DEFAULT_MAX_REQUEST_BODY_SIZE: NonZeroUsize =
    NonZeroUsize::new(agentic_core::executor::DEFAULT_MAX_REQUEST_BODY_SIZE_BYTES).expect("default is nonzero");

#[derive(Clone, Default)]
pub struct WebSocketTracker {
    inner: Arc<WebSocketTrackerInner>,
}

struct WebSocketTrackerInner {
    active: AtomicUsize,
    idle: Notify,
    metrics: WebSocketMetrics,
    #[cfg(debug_assertions)]
    local_completion_barrier: std::sync::Mutex<Option<LocalCompletionBarrier>>,
}

/// Bounds readiness work and records dependency health transitions per server.
#[derive(Clone)]
pub struct ReadinessTracker {
    inner: Arc<ReadinessTrackerInner>,
}

struct ReadinessTrackerInner {
    probe: Semaphore,
    status: AtomicU8,
}

const READINESS_UNKNOWN: u8 = 0;
const READINESS_READY: u8 = 1;
const READINESS_NOT_READY: u8 = 2;

/// Exclusive ownership of one dependency readiness probe.
pub struct ReadinessProbe<'a> {
    tracker: &'a ReadinessTracker,
    _permit: SemaphorePermit<'a>,
}

impl Default for ReadinessTracker {
    fn default() -> Self {
        Self {
            inner: Arc::new(ReadinessTrackerInner {
                probe: Semaphore::new(1),
                status: AtomicU8::new(READINESS_UNKNOWN),
            }),
        }
    }
}

impl ReadinessTracker {
    /// Start the only allowed in-flight dependency probe.
    #[must_use]
    pub fn try_start_probe(&self) -> Option<ReadinessProbe<'_>> {
        let permit = self.inner.probe.try_acquire().ok()?;
        Some(ReadinessProbe {
            tracker: self,
            _permit: permit,
        })
    }

    /// Return the last completed dependency result, if any.
    #[must_use]
    pub fn last_result(&self) -> Option<bool> {
        match self.inner.status.load(Ordering::Relaxed) {
            READINESS_READY => Some(true),
            READINESS_NOT_READY => Some(false),
            _ => None,
        }
    }
}

impl ReadinessProbe<'_> {
    /// Complete this probe and return whether dependency readiness changed.
    #[must_use]
    pub fn finish(self, ready: bool) -> bool {
        let current = if ready { READINESS_READY } else { READINESS_NOT_READY };
        self.tracker.inner.status.swap(current, Ordering::Relaxed) != current
    }
}

#[cfg(debug_assertions)]
struct LocalCompletionBarrier {
    rehydrated: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

impl Default for WebSocketTrackerInner {
    fn default() -> Self {
        Self::with_metrics(WebSocketMetrics::from_global())
    }
}

impl WebSocketTrackerInner {
    fn with_metrics(metrics: WebSocketMetrics) -> Self {
        Self {
            active: AtomicUsize::new(0),
            idle: Notify::new(),
            metrics,
            #[cfg(debug_assertions)]
            local_completion_barrier: std::sync::Mutex::new(None),
        }
    }
}

pub(crate) struct WebSocketGuard {
    inner: Arc<WebSocketTrackerInner>,
}

impl WebSocketTracker {
    /// A tracker recording its connection and queue metrics with `metrics`
    /// instead of the global meter provider's.
    #[must_use]
    pub fn with_metrics(metrics: WebSocketMetrics) -> Self {
        Self {
            inner: Arc::new(WebSocketTrackerInner::with_metrics(metrics)),
        }
    }

    pub(crate) fn metrics(&self) -> &WebSocketMetrics {
        &self.inner.metrics
    }

    pub(crate) fn track(&self) -> WebSocketGuard {
        self.inner.active.fetch_add(1, Ordering::AcqRel);
        self.inner.metrics.connection_opened();
        WebSocketGuard {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Wait until every upgraded WebSocket task has finished.
    pub async fn wait_until_idle(&self) {
        loop {
            let idle = self.inner.idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if self.inner.active.load(Ordering::Acquire) == 0 {
                return;
            }
            idle.await;
        }
    }

    /// Installs a one-shot test barrier after local WebSocket rehydration.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    #[must_use]
    pub fn install_local_completion_test_barrier(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (rehydrated_tx, rehydrated_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let barrier = LocalCompletionBarrier {
            rehydrated: rehydrated_tx,
            release: release_rx,
        };
        self.inner
            .local_completion_barrier
            .lock()
            .expect("local completion test barrier mutex poisoned")
            .replace(barrier);
        (rehydrated_rx, release_tx)
    }

    #[cfg(debug_assertions)]
    pub(crate) async fn pause_local_completion_after_rehydration(&self) {
        let barrier = self
            .inner
            .local_completion_barrier
            .lock()
            .expect("local completion test barrier mutex poisoned")
            .take();
        if let Some(barrier) = barrier
            && barrier.rehydrated.send(()).is_ok()
        {
            let _ = barrier.release.await;
        }
    }
}

impl Drop for WebSocketGuard {
    fn drop(&mut self) {
        self.inner.metrics.connection_closed();
        if self.inner.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.inner.idle.notify_waiters();
        }
    }
}

/// Server-level configuration read from environment variables.
pub struct ServerConfig {
    pub cors_allowed_origins: Vec<String>,
    /// Serve `/openapi.json` and `/swagger-ui` on the public router.
    /// Controlled by `ENABLE_OPENAPI_DOCS=true`; disabled by default.
    #[cfg(feature = "openapi")]
    pub enable_openapi_docs: bool,
    /// Per-caller request rate on protected routes; `None` disables it.
    pub rate_limit: Option<RateLimitConfig>,
    /// Interval between SSE keep-alive comments; `None` disables them.
    pub sse_keep_alive: Option<Duration>,
}

/// Default interval between SSE keep-alive comments, in seconds.
const DEFAULT_SSE_KEEP_ALIVE_SECONDS: u64 = 15;
/// Environment variable that overrides the interval; `0` disables comments.
const SSE_KEEP_ALIVE_ENV: &str = "AGENTIC_SSE_KEEP_ALIVE_SECONDS";

fn sse_keep_alive_interval() -> Option<Duration> {
    sse_keep_alive_from(std::env::var(SSE_KEEP_ALIVE_ENV).ok().as_deref())
}

/// Parse the configured interval; an unset or invalid value keeps the default,
/// and `0` disables comments.
fn sse_keep_alive_from(value: Option<&str>) -> Option<Duration> {
    let seconds = value
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_SSE_KEEP_ALIVE_SECONDS);
    (seconds > 0).then(|| Duration::from_secs(seconds))
}

impl ServerConfig {
    #[must_use]
    pub fn from_env() -> Self {
        let cors_allowed_origins = std::env::var("CORS_ALLOWED_ORIGINS")
            .ok()
            .as_deref()
            .map(agentic_core::utils::parse_comma_list)
            .unwrap_or_default();
        #[cfg(feature = "openapi")]
        let enable_openapi_docs =
            std::env::var("ENABLE_OPENAPI_DOCS").is_ok_and(|v| v.eq_ignore_ascii_case("true") || v == "1");
        Self {
            cors_allowed_origins,
            #[cfg(feature = "openapi")]
            enable_openapi_docs,
            rate_limit: None,
            sse_keep_alive: sse_keep_alive_interval(),
        }
    }

    fn cors_layer(&self) -> CorsLayer {
        // A lone `*` is the conventional spelling for "allow any origin". It
        // cannot be passed to `AllowOrigin::list` (tower-http panics on it), so
        // keep it as the single sentinel and route it to `AllowOrigin::any`.
        let allow_origin = if self.cors_allowed_origins.is_empty() || self.cors_allowed_origins.iter().any(|o| o == "*")
        {
            AllowOrigin::any()
        } else {
            let origins: Vec<HeaderValue> = self
                .cors_allowed_origins
                .iter()
                .filter_map(|o| o.parse().ok())
                .collect();
            AllowOrigin::list(origins)
        };

        CorsLayer::new()
            .allow_origin(allow_origin)
            .allow_methods(Any)
            .allow_headers(Any)
    }
}

/// Shared application state injected into every handler.
///
/// Both states are always present:
/// - `proxy_state` handles endpoints that pass requests through to the upstream.
/// - `exec_ctx` handles Responses and gateway tool execution, with optional persistence.
#[derive(Clone)]
pub struct AppState {
    pub proxy_state: ProxyState,
    pub exec_ctx: Arc<ExecutionContext>,
    /// Dedicated no-redirect client for inference-service health probes.
    pub llm_readiness_client: reqwest::Client,
    /// Prevents public probes from multiplying dependency work and tracks transitions.
    pub readiness_tracker: ReadinessTracker,
    /// Catalog metadata and readiness for the supervised native runtime; absent in HTTP mode.
    pub direct_status: Option<Arc<DirectInferenceStatus>>,
    /// Shared cancellation signal used to drain long-lived handlers.
    pub shutdown_token: CancellationToken,
    /// Tracks upgraded WebSocket tasks, which Axum does not await during HTTP drain.
    pub websocket_tracker: WebSocketTracker,
    /// Ceiling on serialized inbound request bytes, applied uniformly to every
    /// request-bearing endpoint and to WebSocket messages and frames.
    ///
    /// This bounds the encoded request — JSON overhead, replayed conversation
    /// history, and base64 image attachments included — and is unrelated to the
    /// upstream token context limit. One gateway-wide value keeps `/v1/messages`,
    /// which carries the same inline attachments as `/v1/responses`, aligned with
    /// it; `/v1/conversations` bodies are small enough that a raised ceiling has
    /// no effect on them.
    pub max_request_body_size: NonZeroUsize,
}

/// The gateway's listener: `listener` with Nagle's algorithm disabled on
/// every accepted connection.
///
/// Streamed responses and WebSocket turns are written as several small
/// frames. With Nagle's algorithm on, each frame after the first waits until
/// the client acknowledges the previous one, and clients delay that
/// acknowledgement (about 40 ms on Linux), which stalled every streamed
/// response and WebSocket turn. A connection whose option cannot be set is
/// still served.
///
/// The concrete type lets the server record each connection's peer address,
/// which rate limiting uses to tell callers apart.
pub fn gateway_listener(listener: TcpListener) -> TapIo<TcpListener, fn(&mut TcpStream)> {
    listener.tap_io(disable_nagle as fn(&mut TcpStream))
}

fn disable_nagle(stream: &mut TcpStream) {
    if let Err(error) = stream.set_nodelay(true) {
        tracing::warn!(%error, "failed to disable Nagle's algorithm on an accepted connection");
    }
}

pub fn build_router_with_auth(
    state: AppState,
    server_config: &ServerConfig,
    authenticator: Option<OidcAuthenticator>,
) -> Router {
    let api_key = state
        .proxy_state
        .config
        .openai_api_key
        .as_deref()
        .filter(|key| authenticator.is_none() && !key.is_empty());
    let public_routes: Router<AppState> = documented_public_routes().into();
    #[cfg(feature = "openapi")]
    let public_routes = if server_config.enable_openapi_docs {
        public_routes.merge(crate::openapi::swagger_ui_router())
    } else {
        public_routes
    };
    let upstream_routes: Router<AppState> = documented_upstream_routes().into();
    let upstream_routes = if state.direct_status.is_some() {
        upstream_routes.route_layer(middleware::from_fn(unsupported_endpoint))
    } else {
        upstream_routes
    };
    let mut local_routes: Router<AppState> = documented_retrieval_routes().into();
    let file_search_routes: Router<AppState> = documented_file_search_routes().into();
    local_routes =
        local_routes.merge(file_search_routes.layer(DefaultBodyLimit::max(state.max_request_body_size.get())));
    if state.direct_status.is_none()
        && let Some(key) = api_key
    {
        local_routes = local_routes.route_layer(middleware::from_fn_with_state(key.to_owned(), require_api_key));
    }
    let protected_routes: Router<AppState> = documented_protected_routes().into();
    let model_routes: Router<AppState> = documented_model_wildcard_routes().into();
    let protected_routes = protected_routes
        .merge(model_routes)
        .merge(local_routes)
        .merge(upstream_routes);
    // Layered before authentication, so it runs after it and sees the principal.
    let protected_routes = match server_config.rate_limit {
        Some(config) => protected_routes.route_layer(middleware::from_fn_with_state(
            Arc::new(RateLimiter::new(config)),
            enforce_rate_limit,
        )),
        None => protected_routes,
    };
    let protected_routes = match server_config.sse_keep_alive {
        Some(interval) => protected_routes.route_layer(middleware::from_fn_with_state(interval, keep_alive)),
        None => protected_routes,
    };
    let protected_routes = if let Some(authenticator) = authenticator {
        protected_routes.route_layer(middleware::from_fn_with_state(authenticator, require_oidc))
    } else if let (Some(_), Some(key)) = (&state.direct_status, api_key) {
        protected_routes.route_layer(middleware::from_fn_with_state(key.to_owned(), require_api_key))
    } else {
        protected_routes
    };

    public_routes
        .merge(protected_routes)
        .layer(server_config.cors_layer())
        // Outermost: sees every request after routing, including rejected ones,
        // and holds the server span open across the whole response body.
        .layer(middleware::from_fn_with_state(
            HttpMetrics::from_global(),
            track_request,
        ))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use agentic_core::utils::parse_comma_list;

    use super::*;

    #[test]
    fn cors_allowed_origins_parser_splits_trims_and_drops_empty_entries() {
        assert_eq!(
            parse_comma_list(" https://a.example , http://b.example ,, "),
            ["https://a.example", "http://b.example"]
        );
        assert!(parse_comma_list("").is_empty());
    }

    #[test]
    fn cors_allowed_origins_parser_preserves_wildcard_sentinel() {
        assert_eq!(parse_comma_list("*"), ["*"]);
        assert_eq!(parse_comma_list(" *, https://a.example "), ["*", "https://a.example"]);
    }

    /// A wildcard origin must not reach `AllowOrigin::list`, which panics on it.
    /// Building the layer is enough to catch the regression without a server.
    #[test]
    fn sse_keep_alive_defaults_to_fifteen_seconds_and_zero_disables_it() {
        assert_eq!(sse_keep_alive_from(None), Some(Duration::from_secs(15)));
        assert_eq!(sse_keep_alive_from(Some("2")), Some(Duration::from_secs(2)));
        assert_eq!(sse_keep_alive_from(Some(" 2 ")), Some(Duration::from_secs(2)));
        assert_eq!(sse_keep_alive_from(Some("0")), None);
        assert_eq!(
            sse_keep_alive_from(Some("not-a-number")),
            Some(Duration::from_secs(15)),
            "an invalid value falls back to the default"
        );
    }

    #[test]
    fn cors_layer_accepts_wildcard_without_panicking() {
        let config = ServerConfig {
            cors_allowed_origins: parse_comma_list("*"),
            rate_limit: None,
            sse_keep_alive: None,
            #[cfg(feature = "openapi")]
            enable_openapi_docs: false,
        };
        let _layer = config.cors_layer();
    }

    #[test]
    fn cors_layer_accepts_explicit_origins() {
        let config = ServerConfig {
            cors_allowed_origins: parse_comma_list("https://a.example,https://b.example"),
            rate_limit: None,
            sse_keep_alive: None,
            #[cfg(feature = "openapi")]
            enable_openapi_docs: false,
        };
        let _layer = config.cors_layer();
    }
}
