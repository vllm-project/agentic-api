pub(crate) mod direct;
pub use direct::{DirectInferenceStatus, run_direct};

use std::error::Error as StdError;
use std::future::{Future, IntoFuture};
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::app::{
    AppState, ReadinessTracker, ServerConfig, WebSocketTracker, build_router_with_auth, gateway_listener,
};
use crate::auth::{OidcAuthError, OidcAuthenticator, OidcConfig};
use crate::rate_limit::{RateLimitBackend, RateLimitConfig};
use crate::telemetry::TelemetryError;
use agentic_core::config::Config;
use agentic_core::error::Error as CoreError;
use agentic_core::executor::inference::direct::DirectInferenceBackend;
use agentic_core::executor::{ExecutionContext, SharedRateLimits};
use agentic_core::proxy::ProxyState;
use agentic_core::readiness::{llm_readiness_client, wait_llm_ready};
use tokio::{net::TcpListener, task::JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

const GATEWAY_DRAIN_TIMEOUT: Duration = Duration::from_secs(8);
const FILE_BLOB_CLEANUP_INTERVAL: Duration = Duration::from_secs(30);
/// How often each instance deletes the shared rate-limit buckets that are full again.
const RATE_LIMIT_PRUNE_INTERVAL: Duration = Duration::from_secs(60);
/// How long a shared bucket stays after it is full again, so an instance whose clock runs ahead by less than this
/// does not delete buckets the others still count.
const RATE_LIMIT_PRUNE_GRACE: Duration = Duration::from_secs(60);

/// Transport-level gateway settings resolved before the server starts.
///
/// These are deliberately separate from [`Config`], which carries inference,
/// storage, and tool concerns that core owns.
pub struct GatewayOptions<'a> {
    pub host: &'a str,
    pub port: u16,
    /// Ceiling on serialized inbound request bytes for HTTP bodies and
    /// WebSocket messages and frames.
    pub max_request_body_size: NonZeroUsize,
    /// Per-caller request rate; `None` disables rate limiting.
    pub rate_limit: Option<RateLimitConfig>,
    pub oidc: Option<OidcConfig>,
}

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("failed to initialize OIDC authentication: {0}")]
    Oidc(#[source] OidcAuthError),
    #[error("failed to initialize telemetry: {0}")]
    Telemetry(#[from] TelemetryError),
    #[error("native inference startup failed: {0}")]
    Native(#[source] Box<dyn StdError + Send + Sync>),
}

impl From<OidcAuthError> for ServerError {
    fn from(error: OidcAuthError) -> Self {
        Self::Oidc(error)
    }
}

async fn build_state(
    config: &Config,
    shutdown_token: CancellationToken,
    max_request_body_size: NonZeroUsize,
    direct: Option<Arc<dyn DirectInferenceBackend>>,
) -> Result<AppState, ServerError> {
    let proxy_state = ProxyState::new(config.clone())?;
    // The executor reads `config.max_request_body_size`; the transport keeps its own copy.
    let mut exec_ctx = ExecutionContext::from_config(config).await?;
    if let Some(backend) = direct {
        exec_ctx = exec_ctx.with_direct_inference(backend);
    }
    let exec_ctx = Arc::new(exec_ctx);

    Ok(AppState {
        proxy_state,
        exec_ctx,
        llm_readiness_client: llm_readiness_client()?,
        direct_status: None,
        readiness_tracker: ReadinessTracker::default(),
        shutdown_token,
        websocket_tracker: WebSocketTracker::default(),
        max_request_body_size,
    })
}

async fn serve_gateway(
    state: AppState,
    host: &str,
    port: u16,
    authenticator: Option<OidcAuthenticator>,
    rate_limit: Option<RateLimitConfig>,
) -> Result<(), ServerError> {
    let addr = format!("{host}:{port}");
    let server_config = ServerConfig {
        rate_limit,
        ..ServerConfig::from_env()
    };
    let shutdown_token = state.shutdown_token.clone();
    let websocket_tracker = state.websocket_tracker.clone();
    let messages_threads = state.exec_ctx.messages.threads.clone();
    let shutdown_on_error = shutdown_token.clone();
    let cleanup_service = state.exec_ctx.file_handler.service().cloned();
    let background_jobs = state.exec_ctx.background_jobs().clone();
    let shared_rate_limits = rate_limit
        .filter(|config| config.backend() == RateLimitBackend::Database)
        .and_then(|_| state.exec_ctx.shared_rate_limits());
    let router = build_router_with_auth(state, &server_config, authenticator);
    let listener = TcpListener::bind(&addr).await?;
    let addr = listener.local_addr()?;
    info!("gateway listening on {addr}");
    let mut cleanup_workers = JoinSet::new();
    if let Ok(service) = cleanup_service {
        let cleanup_shutdown = shutdown_token.clone();
        cleanup_workers.spawn(async move {
            let mut interval = tokio::time::interval_at(
                tokio::time::Instant::now() + FILE_BLOB_CLEANUP_INTERVAL,
                FILE_BLOB_CLEANUP_INTERVAL,
            );
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    () = cleanup_shutdown.cancelled() => break,
                    _ = interval.tick() => {
                        if let Err(error) = service.reconcile_blob_cleanup().await {
                            warn!(%error, "file blob reconciliation failed; will retry");
                        }
                    }
                }
            }
        });
    }
    if let Some(buckets) = shared_rate_limits {
        cleanup_workers.spawn(prune_rate_limit_buckets(buckets, shutdown_token.clone()));
    }
    // Rate limiting tells callers apart by peer address when OIDC is off.
    let server = axum::serve(
        gateway_listener(listener),
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown({
        let background_jobs = background_jobs.clone();
        async move {
            shutdown_token.cancelled().await;
            // Stop admitting and stop running jobs while connections drain.
            background_jobs.begin_shutdown();
        }
    })
    .into_future();
    tokio::pin!(server);
    let maintenance = async {
        let mut expiry = tokio::time::interval(Duration::from_secs(10));
        loop {
            expiry.tick().await;
            if let Err(error) = messages_threads.maintain().await {
                tracing::error!(%error, "Messages thread maintenance failed");
            }
        }
    };
    let result = tokio::select! {
        result = &mut server => result,
        () = maintenance => Ok(()),
    };
    if result.is_err() {
        shutdown_on_error.cancel();
    }
    // JoinSet aborts its tasks if this server future is dropped early. On a
    // normal exit, abort and join the periodic workers before returning.
    cleanup_workers.abort_all();
    while let Some(joined) = cleanup_workers.join_next().await {
        if let Err(error) = joined
            && !error.is_cancelled()
        {
            warn!(%error, "periodic cleanup worker failed");
        }
    }
    websocket_tracker.wait_until_idle().await;
    messages_threads.shutdown().await;
    // Each stopped job records its row `failed` within the drain timeout.
    background_jobs.shutdown().await;
    result?;
    Ok(())
}

async fn serve_gateway_until_signal(
    state: AppState,
    host: &str,
    port: u16,
    authenticator: Option<OidcAuthenticator>,
    rate_limit: Option<RateLimitConfig>,
) -> Result<(), ServerError> {
    let shutdown_token = state.shutdown_token.clone();
    let gateway = serve_gateway(state, host, port, authenticator, rate_limit);
    tokio::pin!(gateway);

    tokio::select! {
        result = &mut gateway => result,
        () = shutdown_signal()? => {
            info!("shutdown signal received");
            shutdown_token.cancel();
            drain_gateway(gateway.as_mut()).await
        }
    }
}

async fn drain_gateway<F>(gateway: Pin<&mut F>) -> Result<(), ServerError>
where
    F: Future<Output = Result<(), ServerError>>,
{
    if let Ok(result) = tokio::time::timeout(GATEWAY_DRAIN_TIMEOUT, gateway).await {
        result
    } else {
        warn!(
            timeout_seconds = GATEWAY_DRAIN_TIMEOUT.as_secs(),
            "gateway drain timed out; closing remaining connections"
        );
        Ok(())
    }
}

/// Register graceful shutdown signals before starting managed resources.
///
/// # Errors
/// Returns an error if a signal listener cannot be installed.
#[cfg(unix)]
pub fn shutdown_signal() -> Result<impl Future<Output = ()>, std::io::Error> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
        }
    })
}

/// Register graceful shutdown signals before starting managed resources.
///
/// # Errors
/// Returns an error if a signal listener cannot be installed.
#[cfg(not(unix))]
pub fn shutdown_signal() -> Result<impl Future<Output = ()>, std::io::Error> {
    let mut interrupt = tokio::signal::windows::ctrl_c()?;
    Ok(async move {
        interrupt.recv().await;
    })
}

async fn wait_until_llm_ready(config: &Config) -> Result<(), ServerError> {
    if config.skip_llm_ready_check {
        info!("skipping LLM readiness check: {}", config.llm_api_base);
        return Ok(());
    }

    wait_llm_ready(config).await?;
    info!("LLM ready: {}", config.llm_api_base);
    Ok(())
}

/// Delete the shared rate-limit buckets that have been full again for a while, until `shutdown`.
async fn prune_rate_limit_buckets(buckets: SharedRateLimits, shutdown: CancellationToken) {
    let mut interval = tokio::time::interval_at(
        tokio::time::Instant::now() + RATE_LIMIT_PRUNE_INTERVAL,
        RATE_LIMIT_PRUNE_INTERVAL,
    );
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => break,
            _ = interval.tick() => {
                let Some(before) = SystemTime::now().checked_sub(RATE_LIMIT_PRUNE_GRACE) else {
                    continue;
                };
                if let Err(error) = buckets.prune(before).await {
                    warn!(%error, "rate-limit bucket pruning failed; will retry");
                }
            }
        }
    }
}

/// Start the gateway after the LLM becomes ready.
///
/// # Errors
///
/// Returns an error if OIDC discovery or verification-key loading, DB
/// initialisation, LLM readiness polling, or the server binding fails.
pub async fn run(config: Config, gateway: GatewayOptions<'_>) -> Result<(), ServerError> {
    let GatewayOptions {
        host,
        port,
        max_request_body_size,
        rate_limit,
        oidc,
    } = gateway;
    let authenticator = match oidc {
        Some(oidc) => Some(OidcAuthenticator::discover(oidc).await?),
        None => None,
    };
    wait_until_llm_ready(&config).await?;
    let state = build_state(&config, CancellationToken::new(), max_request_body_size, None).await?;
    serve_gateway_until_signal(state, host, port, authenticator, rate_limit).await
}

/// Spawn vLLM as a subprocess and run the gateway in the foreground.
///
/// # Errors
///
/// Returns an error if OIDC discovery or verification-key loading fails, vLLM
/// fails to start, DB initialisation fails, or the gateway errors.
pub async fn run_with_llm(
    config: Config,
    gateway: GatewayOptions<'_>,
    llm_args: Vec<String>,
) -> Result<(), ServerError> {
    let GatewayOptions {
        host,
        port,
        max_request_body_size,
        rate_limit,
        oidc,
    } = gateway;
    let authenticator = match oidc {
        Some(oidc) => Some(OidcAuthenticator::discover(oidc).await?),
        None => None,
    };
    // Register signal handlers before spawning the owned subprocess, and
    // retain the same listener across startup and serving so no signal is lost.
    let shutdown = shutdown_signal()?;
    tokio::pin!(shutdown);
    let mut cmd = tokio::process::Command::new("python");
    cmd.arg("-m").arg("vllm.entrypoints.openai.api_server");
    cmd.args(&llm_args);
    cmd.kill_on_drop(true);

    let mut child = cmd.spawn()?;
    info!("spawned vLLM subprocess (pid {})", child.id().unwrap_or(0));

    let shutdown_token = CancellationToken::new();
    let result = async {
        let state = tokio::select! {
            biased;
            () = &mut shutdown => {
                info!("shutdown signal received during startup");
                return Ok(());
            }
            status = child.wait() => {
                let status = status?;
                return Err(ServerError::from(CoreError::LlmProcessExited { status: status.to_string() }));
            }
            state = async {
                wait_until_llm_ready(&config).await?;
                build_state(&config, shutdown_token.clone(), max_request_body_size, None).await
            } => state?,
        };

        let gateway = serve_gateway(state, host, port, authenticator, rate_limit);
        tokio::pin!(gateway);

        tokio::select! {
            gateway = &mut gateway => gateway,
            status = child.wait() => {
                shutdown_token.cancel();
                let status = status?;
                Err(ServerError::from(CoreError::LlmProcessExited { status: status.to_string() }))
            },
            () = &mut shutdown => {
                info!("shutdown signal received");
                shutdown_token.cancel();
                drain_gateway(gateway.as_mut()).await
            }
        }
    }
    .await;

    let _ = child.kill().await;
    let _ = child.wait().await;
    result
}

#[cfg(test)]
mod tests {
    use super::{ServerError, drain_gateway};
    use agentic_core::error::Error as CoreError;

    #[tokio::test(start_paused = true)]
    async fn gateway_drain_is_bounded() {
        let gateway = std::future::pending::<Result<(), ServerError>>();
        tokio::pin!(gateway);

        drain_gateway(gateway.as_mut()).await.unwrap();
    }

    #[tokio::test]
    async fn gateway_drain_preserves_server_errors() {
        let gateway = std::future::ready(Err(ServerError::from(CoreError::Config("gateway failed".to_owned()))));
        tokio::pin!(gateway);

        let error = drain_gateway(gateway.as_mut()).await.unwrap_err();

        assert_eq!(error.to_string(), "gateway failed");
    }
}
