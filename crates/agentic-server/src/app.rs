use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

use axum::Router;
use axum::middleware;
use axum::routing::{get, post};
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

use crate::auth::api_key::require_api_key;
use crate::auth::{ANTHROPIC_COUNT_TOKENS_PATH, ANTHROPIC_MESSAGES_PATH, OidcAuthenticator, require_oidc};
use crate::handler::http::{agent_sessions, file_search};
use crate::handler::{
    cancel_response, chat_completions, compact_response, completions, count_tokens, create_conversation, create_item,
    delete_conversation, delete_item, delete_response, embeddings, health, list_input_items, list_items, messages,
    models, ready, responses, responses_ws_with_auth, retrieve_conversation, retrieve_item, retrieve_model,
    retrieve_response, transcriptions, translations, update_conversation,
};
use crate::rate_limit::{RateLimitConfig, RateLimiter, enforce_rate_limit};
use crate::server::DirectInferenceStatus;
use crate::server::direct::unsupported_endpoint;
use crate::telemetry::http::{HttpMetrics, track_request};
use crate::telemetry::websocket::WebSocketMetrics;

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

/// Parse the comma-separated `CORS_ALLOWED_ORIGINS` value.
///
/// `*` is kept verbatim as a sentinel so [`ServerConfig::cors_layer`] can map it
/// to `AllowOrigin::any()`; passing it to `AllowOrigin::list` panics.
fn parse_cors_allowed_origins(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .map(str::to_owned)
        .collect()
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
}

impl ServerConfig {
    #[must_use]
    pub fn from_env() -> Self {
        let cors_allowed_origins = std::env::var("CORS_ALLOWED_ORIGINS")
            .ok()
            .as_deref()
            .map(parse_cors_allowed_origins)
            .unwrap_or_default();
        #[cfg(feature = "openapi")]
        let enable_openapi_docs =
            std::env::var("ENABLE_OPENAPI_DOCS").is_ok_and(|v| v.eq_ignore_ascii_case("true") || v == "1");
        Self {
            cors_allowed_origins,
            #[cfg(feature = "openapi")]
            enable_openapi_docs,
            rate_limit: None,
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
    /// vLLM base URL — used by the `/ready` health probe.
    pub llm_api_base: String,
    /// Whether `/ready` should omit the upstream health check.
    pub skip_llm_ready_check: bool,
    /// Server-configured API key; used as fallback when the request carries no
    /// `Authorization` header on the executor path. Also authenticates local
    /// response retrieval, conversations, and file/vector-store routes when
    /// OIDC is disabled.
    pub openai_api_key: Option<String>,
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

pub fn build_router(state: AppState, server_config: &ServerConfig) -> Router {
    build_router_with_auth(state, server_config, None)
}

pub fn build_router_with_auth(
    state: AppState,
    server_config: &ServerConfig,
    authenticator: Option<OidcAuthenticator>,
) -> Router {
    let public_routes = Router::new().route("/health", get(health)).route("/ready", get(ready));
    #[cfg(feature = "openapi")]
    let public_routes = if server_config.enable_openapi_docs {
        public_routes.merge(crate::openapi::swagger_ui_router())
    } else {
        public_routes
    };
    // Retrieval, cancellation, and deletion act on local storage, so they cannot rely on upstream
    // credential validation.
    let mut retrieval_route = get(retrieve_response).delete(delete_response);
    let mut cancel_route = post(cancel_response);
    let mut input_items_route = get(list_input_items);
    if authenticator.is_none()
        && let Some(key) = state.openai_api_key.as_ref().filter(|key| !key.is_empty())
    {
        retrieval_route = retrieval_route.route_layer(middleware::from_fn_with_state(key.clone(), require_api_key));
        cancel_route = cancel_route.route_layer(middleware::from_fn_with_state(key.clone(), require_api_key));
        input_items_route = input_items_route.route_layer(middleware::from_fn_with_state(key.clone(), require_api_key));
    }
    let mut file_search_routes = file_search::router(state.max_request_body_size.get());
    if authenticator.is_none()
        && let Some(key) = state.openai_api_key.as_ref().filter(|key| !key.is_empty())
    {
        file_search_routes =
            file_search_routes.route_layer(middleware::from_fn_with_state(key.clone(), require_api_key));
    }
    let upstream_routes = Router::new()
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/completions", post(completions))
        .route("/v1/embeddings", post(embeddings))
        .route("/v1/audio/transcriptions", post(transcriptions))
        .route("/v1/audio/translations", post(translations))
        .route(ANTHROPIC_MESSAGES_PATH, post(messages))
        .route(ANTHROPIC_COUNT_TOKENS_PATH, post(count_tokens));
    let upstream_routes = if state.direct_status.is_some() {
        upstream_routes.route_layer(middleware::from_fn(unsupported_endpoint))
    } else {
        upstream_routes
    };
    let mut conversation_routes = Router::new()
        .route("/v1/conversations", post(create_conversation))
        .route(
            "/v1/conversations/{conversation_id}",
            get(retrieve_conversation)
                .post(update_conversation)
                .delete(delete_conversation),
        )
        .route(
            "/v1/conversations/{conversation_id}/items",
            post(create_item).get(list_items),
        )
        .route(
            "/v1/conversations/{conversation_id}/items/{item_id}",
            get(retrieve_item).delete(delete_item),
        )
        .merge(agent_sessions::router());
    if authenticator.is_none()
        && let Some(key) = state.openai_api_key.as_ref().filter(|key| !key.is_empty())
    {
        conversation_routes =
            conversation_routes.route_layer(middleware::from_fn_with_state(key.clone(), require_api_key));
    }
    let protected_routes = Router::new()
        .merge(upstream_routes)
        .merge(file_search_routes)
        .merge(conversation_routes)
        .route("/v1/models", get(models))
        // A wildcard, because model IDs such as `org/name` contain slashes.
        .route("/v1/models/{*model}", get(retrieve_model))
        .route("/v1/responses", post(responses).get(responses_ws_with_auth))
        .route("/v1/responses/compact", post(compact_response))
        .route("/v1/responses/{response_id}", retrieval_route)
        .route("/v1/responses/{response_id}/cancel", cancel_route)
        .route("/v1/responses/{response_id}/input_items", input_items_route);
    // Layered before authentication, so it runs after it and sees the principal.
    let protected_routes = match server_config.rate_limit {
        Some(config) => protected_routes.route_layer(middleware::from_fn_with_state(
            Arc::new(RateLimiter::new(config)),
            enforce_rate_limit,
        )),
        None => protected_routes,
    };
    let protected_routes = match authenticator {
        Some(authenticator) => {
            protected_routes.route_layer(middleware::from_fn_with_state(authenticator, require_oidc))
        }
        None => match (
            state.direct_status.as_ref(),
            state.openai_api_key.as_ref().filter(|key| !key.is_empty()),
        ) {
            (Some(_), Some(key)) => {
                protected_routes.route_layer(middleware::from_fn_with_state(key.clone(), require_api_key))
            }
            _ => protected_routes,
        },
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
    use super::*;

    #[test]
    fn cors_allowed_origins_parser_splits_trims_and_drops_empty_entries() {
        assert_eq!(
            parse_cors_allowed_origins(" https://a.example , http://b.example ,, "),
            ["https://a.example", "http://b.example"]
        );
        assert!(parse_cors_allowed_origins("").is_empty());
    }

    #[test]
    fn cors_allowed_origins_parser_preserves_wildcard_sentinel() {
        assert_eq!(parse_cors_allowed_origins("*"), ["*"]);
        assert_eq!(
            parse_cors_allowed_origins(" *, https://a.example "),
            ["*", "https://a.example"]
        );
    }

    /// A wildcard origin must not reach `AllowOrigin::list`, which panics on it.
    /// Building the layer is enough to catch the regression without a server.
    #[test]
    fn cors_layer_accepts_wildcard_without_panicking() {
        let config = ServerConfig {
            cors_allowed_origins: parse_cors_allowed_origins("*"),
            rate_limit: None,
            #[cfg(feature = "openapi")]
            enable_openapi_docs: false,
        };
        let _layer = config.cors_layer();
    }

    #[test]
    fn cors_layer_accepts_explicit_origins() {
        let config = ServerConfig {
            cors_allowed_origins: parse_cors_allowed_origins("https://a.example,https://b.example"),
            rate_limit: None,
            #[cfg(feature = "openapi")]
            enable_openapi_docs: false,
        };
        let _layer = config.cors_layer();
    }
}
