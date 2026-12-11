use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use super::messages_threads::MessagesThreadStore;
use crate::config::{Config, ResponsesConfig, SqliteConfig, default_database_url};
use crate::error::Error;
use crate::executor::background::BackgroundJobs;
#[cfg(test)]
use crate::executor::background::LeaseTiming;
use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::executor::gateway::GatewaySchedulerPolicy;
use crate::executor::inference::direct::DirectInferenceBackend;
use crate::executor::messages_server_tools::sealing::{MessagesResultKey, process_result_key};
use crate::executor::modes::{ConversationHandler, FileHandler, ResponseHandler};
use crate::executor::multi_agent::ValidatedTreeCheckpoint;
use crate::executor::session::ResponseContinuation;
use crate::executor::telemetry::ExecutorMetrics;
use crate::storage::backend::redact_database_urls;
use crate::storage::schema::verify_persistence_ready;
use crate::storage::{
    ConversationStore, DatabaseBackend, ResponseCheckpoint, ResponseStore, create_pool_with_schema_and_configs,
};
use crate::tool::{
    GatewayExecutorRegistration, GatewayExecutors, McpDiscoveryState, SelectedNames, ToolError,
    file_search::FileSearchService,
};
use crate::types::io::{InOutItem, ToolChoice};
use crate::types::messages::{GatewayToolMap, UpstreamServerTools};
use crate::types::model_capabilities::ModelCapabilities;
use crate::types::request_response::RequestPayload;

mod identity;

/// Env var configuring client-tool → gateway-executor aliases for `/v1/messages`
/// (e.g. `WebSearch=web_search`). Empty/unset means no aliases — client
/// functions stay client-owned (the ownership doctrine's default).
const GATEWAY_TOOL_ALIASES_ENV: &str = "MESSAGES_GATEWAY_TOOL_ALIASES";
/// Env var naming native server tools the upstream runs itself; the constant
/// is the typed policy's own so docs and parsing share one spelling.
const UPSTREAM_SERVER_TOOLS_ENV: &str = crate::types::messages::UPSTREAM_SERVER_TOOLS_ENV;

/// Context built by `rehydrate`, threaded through the execute pipeline.
#[derive(Debug)]
pub struct RequestContext {
    /// Private canonical tree for stored or connection-local continuation.
    pub multi_agent_tree: Option<ValidatedTreeCheckpoint>,
    /// Client request. Before relaxing the inference selector, an omitted `tool_choice`
    /// is filled with its resolved value so public response metadata stays consistent.
    pub original_request: RequestPayload,
    /// Enriched request with rehydrated conversation history injected into `.input`.
    /// This is the request forwarded to the LLM.
    pub enriched_request: RequestPayload,
    /// This turn's client-facing input items for persistence. An in-turn compaction can replace
    /// them with its window; persistence then appends the turn's public output.
    pub new_input_items: Vec<InOutItem>,
    /// Our generated response ID (uuid7 with "resp_" prefix).
    pub response_id: String,
    /// Resolved conversation ID. `None` when `store=false` or non-conversational.
    pub conversation_id: Option<String>,
    /// The turn this request continues (a stored response, a conversation's latest turn, or a session parent), as
    /// rehydration read it: its metadata and stored history, which persistence extends.
    pub checkpoint: Option<ResponseCheckpoint>,
    /// Optional transient-session lease and canonical parent snapshot. Never serialized.
    pub continuation: Option<ResponseContinuation>,
}

impl RequestContext {
    /// A context attached to no stored turn, conversation, or session yet, and with no input items of its own to
    /// persist: an internal summary or agent-round request as it stays, or a client turn before rehydration.
    pub(super) fn fresh(
        original_request: RequestPayload,
        enriched_request: RequestPayload,
        response_id: String,
    ) -> Self {
        Self {
            multi_agent_tree: None,
            original_request,
            enriched_request,
            new_input_items: Vec::new(),
            response_id,
            conversation_id: None,
            checkpoint: None,
            continuation: None,
        }
    }

    /// Submitted or inherited selector for public metadata and continuation settings.
    /// The enriched selector is only a fallback before any inference override.
    pub(super) fn public_tool_choice(&self) -> Option<&ToolChoice> {
        self.original_request
            .tool_choice
            .as_ref()
            .or(self.enriched_request.tool_choice.as_ref())
    }

    /// Moves the public selector out, as persistence records it.
    pub(super) fn take_public_tool_choice(&mut self) -> Option<ToolChoice> {
        self.original_request
            .tool_choice
            .take()
            .or_else(|| self.enriched_request.tool_choice.take())
    }

    /// Which of the selector's function names this request checks: all of them for a selector it sent, and only the
    /// discovered MCP tool names for one it inherited. A request that continues a turn and sends neither `tools` nor
    /// `tool_choice` keeps the stored selector; the version that stored it accepted its other names, but only this
    /// request's discovery says which MCP tools a server offers now. Read before [`Self::relax_tool_choice`] fills in
    /// the original selector.
    pub(super) fn checked_tool_choice_names(&self) -> SelectedNames {
        if self.checkpoint.is_some()
            && self.original_request.tools.is_none()
            && self.original_request.tool_choice.is_none()
        {
            SelectedNames::Mcp
        } else {
            SelectedNames::All
        }
    }

    /// Checks the function selectors in `tool_choice` against the functions the model is offered once MCP discovery is
    /// in `discovery`, covering the names [`Self::checked_tool_choice_names`] gives.
    ///
    /// # Errors
    ///
    /// The selector's [`ToolError`] when it names a function the model is not offered.
    pub(crate) fn validate_function_tool_choice(&self, discovery: McpDiscoveryState) -> Result<(), ToolError> {
        self.enriched_request
            .validate_function_tool_choice(discovery, self.checked_tool_choice_names())
    }

    /// Allow a follow-up inference to finish after tool execution, retaining the
    /// submitted or inherited selector on the public request.
    pub(super) fn relax_tool_choice(&mut self) {
        let tool_choice = self.enriched_request.tool_choice.replace(ToolChoice::Auto);
        if self.original_request.tool_choice.is_none() {
            self.original_request.tool_choice = tool_choice;
        }
    }

    /// The request's `max_tool_calls` limit. Admission already rejected an
    /// invalid value, so `None` means the request set no limit.
    #[must_use]
    pub fn max_tool_calls(&self) -> Option<NonZeroU64> {
        self.original_request.max_tool_calls_limit().ok().flatten()
    }
}

/// Runtime dependencies passed into [`ExecuteRequest`](crate::executor::ExecuteRequest).
///
/// Owns the storage handlers, HTTP client, and LLM endpoint configuration.
/// Per-request auth is supplied via [`crate::executor::engine::ExecuteRequest::with_auth`]
/// rather than stored here, keeping this context purely shared and immutable.
#[derive(Clone, Debug)]
pub struct ExecutionContext {
    /// The executor's file ingestion and retrieval handler, available when persistence is
    /// configured. It owns the one file service, which the HTTP Files API routes share.
    pub file_handler: FileHandler,
    /// Ceiling on serialized inbound request bytes; resolved file content counts against it.
    pub(crate) max_request_body_size: usize,
    pub conv_handler: ConversationHandler,
    pub resp_handler: ResponseHandler,
    pub client: Arc<reqwest::Client>,
    pub gateway_executors: GatewayExecutors,
    /// Client-tool → gateway-executor aliases for the `/v1/messages` loop
    /// (e.g. Claude Code's `WebSearch` → `web_search`). Empty unless configured.
    pub messages_gateway_tools: GatewayToolMap,
    /// Native server-tool versions the upstream runs itself; their
    /// declarations and blocks pass through unchanged. Empty by default.
    pub messages_upstream_server_tools: UpstreamServerTools,
    /// The operator's key for search results returned to Messages clients;
    /// without one, a key generated once per process is used.
    messages_result_key: Option<Arc<MessagesResultKey>>,
    /// Durable Anthropic message threads, independent of Responses objects.
    pub messages_threads: MessagesThreadStore,
    /// Base URL for the LLM backend, e.g. `"http://localhost:8000"`.
    pub llm_base_url: String,
    /// Maximum wait for the next body chunk in a streaming request, including HTTP error bodies.
    /// Bounds sending/receiving response headers and each body chunk read; `Duration::ZERO` disables the timeout.
    /// Sourced from the `STREAMING_CHUNK_TIMEOUT_S` environment variable, defaulting to
    /// [`DEFAULT_STREAMING_TIMEOUT`] when unset or unparseable.
    pub streaming_timeout: Duration,
    /// Bounded-concurrency policy applied to gateway-owned calls in each round.
    pub(crate) gateway_scheduler_policy: GatewaySchedulerPolicy,
    pub responses_config: ResponsesConfig,
    pub(crate) direct_inference: Option<Arc<dyn DirectInferenceBackend>>,
    pub model_capabilities: ModelCapabilities,
    /// Execution, stage, token, and timing instruments. Defaults to the
    /// globally registered meter provider at construction time.
    pub metrics: ExecutorMetrics,
    storage_pool: Option<Arc<crate::storage::DbPool>>,
    background: BackgroundJobs,
}

impl ExecutionContext {
    /// Returns the full URL for the `/v1/responses` endpoint.
    #[must_use]
    pub fn responses_url(&self) -> String {
        format!("{}/v1/responses", self.llm_base_url)
    }

    /// Use an injected native runtime for Responses inference, including compaction.
    /// Shared history, tools, response assembly, and persistence stay in the executor.
    #[must_use]
    pub fn with_direct_inference(mut self, backend: Arc<dyn DirectInferenceBackend>) -> Self {
        self.direct_inference = Some(backend);
        self
    }

    /// Rebuild the background jobs with a lease short enough for tests to observe renewals.
    #[cfg(test)]
    pub(crate) fn with_background_timing(mut self, timing: LeaseTiming) -> Self {
        self.background =
            BackgroundJobs::with_timing(self.resp_handler.clone(), self.responses_config.background, timing);
        self
    }

    /// The background jobs this context admits, cancels, and shuts down.
    #[must_use]
    pub fn background_jobs(&self) -> &BackgroundJobs {
        &self.background
    }

    /// The key that seals and opens search results returned to Messages clients.
    ///
    /// # Errors
    /// Returns an error when no key is configured and the system random number
    /// generator cannot provide one.
    pub fn messages_result_key(&self) -> ExecutorResult<&MessagesResultKey> {
        match &self.messages_result_key {
            Some(key) => Ok(key),
            None => process_result_key().map_err(|error| ExecutorError::StreamError(error.to_string())),
        }
    }

    /// Validates that `request` only uses parameters supported by the configured
    /// model capabilities and deployment settings.
    ///
    /// Rehydration and compaction call this automatically; handlers that need to
    /// reject unsupported requests before acquiring session or checkpoint state
    /// can call it up front.
    ///
    /// # Errors
    /// Returns [`ExecutorError::UnsupportedParameter`] when `request` uses a
    /// parameter unsupported for its model or deployment configuration.
    pub fn validate_supported_parameters(&self, request: &RequestPayload) -> ExecutorResult<()> {
        request.ensure_supported_parameters(
            self.model_capabilities.for_model(&request.model),
            self.responses_config.prompt_cache_options_supported,
        )?;
        Ok(())
    }

    /// Checks whether configured persistence can execute a bounded query.
    pub async fn storage_ready(&self, timeout: Duration) -> bool {
        let Some(pool) = &self.storage_pool else {
            return true;
        };
        matches!(
            tokio::time::timeout(timeout, verify_persistence_ready(pool.as_ref())).await,
            Ok(Ok(()))
        )
    }

    /// Returns the configured persistence pool, if storage is enabled.
    #[must_use]
    pub fn storage_pool(&self) -> Option<&crate::storage::DbPool> {
        self.storage_pool.as_deref()
    }

    /// Drops the persistence pool, so readiness no longer probes it.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn detach_storage_pool(&mut self) {
        self.storage_pool = None;
    }

    /// Uses these handlers, and runs background responses on the new response handler's store.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn replace_handlers(&mut self, conv_handler: ConversationHandler, resp_handler: ResponseHandler) {
        self.conv_handler = conv_handler;
        self.resp_handler = resp_handler;
        self.background = BackgroundJobs::new(self.resp_handler.clone(), self.responses_config.background);
    }

    /// Seal the search results returned to Messages clients with `key`, so they
    /// stay readable across restarts and by every replica holding the same key.
    #[must_use]
    pub fn with_messages_result_key(mut self, key: MessagesResultKey) -> Self {
        self.messages_result_key = Some(Arc::new(key));
        self
    }

    /// Build an `ExecutionContext` directly from [`Config`](crate::config::Config).
    ///
    /// Creates the database pool, both storage handlers, and an HTTP client
    /// internally so callers don't need to depend on the storage layer.
    ///
    /// First reads `MESSAGES_GATEWAY_TOOL_ALIASES` and `MESSAGES_UPSTREAM_SERVER_TOOLS` (each before its value in
    /// `cfg`), `AGENTIC_MESSAGES_RESULT_KEY` and `STREAMING_CHUNK_TIMEOUT_S`.
    ///
    /// # Errors
    ///
    /// Returns an error if an environment setting is malformed, the database pool
    /// cannot be opened, or the schema migration fails.
    pub async fn from_config(cfg: &Config) -> Result<Self, Error> {
        Self::from_config_and_settings(cfg, EnvironmentSettings::from_env(cfg)?).await
    }

    /// Builds the context from `cfg` and `settings` already resolved, reading none of those settings from the
    /// environment.
    pub(crate) async fn from_config_and_settings(cfg: &Config, settings: EnvironmentSettings) -> Result<Self, Error> {
        let default_db_url = cfg.db_url.is_none().then(default_database_url).transpose()?;
        let db_url = cfg
            .db_url
            .as_deref()
            .or(default_db_url.as_deref())
            .ok_or_else(|| Error::Config("default database URL was not resolved".to_owned()))?;
        let database_backend = DatabaseBackend::from_url(db_url)
            .map_err(|error| Error::Config(format!("invalid DATABASE_URL: {error}")))?;
        // Only the default database in the Agentic API home is recreated when it holds data from an earlier release;
        // a configured URL is never recreated, even one naming the same file.
        let sqlite = SqliteConfig {
            recreate_outdated_schema: default_db_url.is_some(),
            ..cfg.sqlite
        };
        let pool = create_pool_with_schema_and_configs(Some(db_url), sqlite, cfg.postgres)
            .await
            .map_err(|error| database_open_error(database_backend, &error))?;
        crate::storage::schema::verify_persistence_writable(pool.as_ref())
            .await
            .map_err(|error| database_open_error(database_backend, &error))?;
        let messages_threads = MessagesThreadStore::new(Arc::clone(&pool));

        let conv_handler = ConversationHandler::new(ConversationStore::new(pool.clone()));
        let resp_handler = ResponseHandler::new(ResponseStore::new(pool.clone()));
        let background = BackgroundJobs::new(resp_handler.clone(), cfg.responses.background);
        // Rows whose owner stopped renewing are failed now; live instances keep theirs.
        match background.recover().await {
            Ok(0) => {}
            Ok(failed) => tracing::info!(failed, "failed background responses left by a stopped gateway instance"),
            Err(error) => tracing::warn!(error = %error, "cannot recover background responses at startup"),
        }
        let client = Arc::new(
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .build()
                .map_err(|error| Error::Config(format!("failed to build upstream HTTP client: {error}")))?,
        );
        let mut gateway_executors = GatewayExecutors::from_config(Arc::clone(&client), &cfg.tools)
            .map_err(|error| Error::Config(format!("failed to validate configured gateway tool policies: {error}")))?;
        let file_search =
            FileSearchService::configured(Arc::clone(&pool), Arc::clone(&client), cfg.tools.file_search.clone())
                .await
                .map_err(|error| {
                    tracing::error!(
                        error = ?error,
                        sqlite_vec_extension_path = ?cfg.tools.file_search.sqlite_vec_extension_path,
                        "file search initialization failed"
                    );
                    Error::Config(error.public_message())
                })?;
        if let Err(error) = file_search.reconcile_blob_cleanup().await {
            tracing::warn!(%error, "file blob reconciliation will retry while the gateway runs");
        }
        gateway_executors.insert(GatewayExecutorRegistration::FileSearch(Arc::new(
            crate::tool::file_search::FileSearchHandler::new(file_search.clone()),
        )));
        Ok(Self {
            file_handler: FileHandler::new(file_search),
            max_request_body_size: cfg.max_request_body_size,
            conv_handler,
            resp_handler,
            client,
            gateway_executors,
            messages_gateway_tools: settings.messages_gateway_tools,
            messages_upstream_server_tools: settings.messages_upstream_server_tools,
            messages_result_key: settings.messages_result_key.map(Arc::new),
            llm_base_url: cfg.llm_api_base.clone(),
            messages_threads,
            streaming_timeout: settings.streaming_timeout,
            gateway_scheduler_policy: GatewaySchedulerPolicy::new(cfg.tools.max_concurrent_gateway_calls),
            responses_config: cfg.responses,
            direct_inference: None,
            model_capabilities: cfg.model_capabilities.clone(),
            metrics: ExecutorMetrics::from_global(),
            storage_pool: Some(pool),
            background,
        })
    }
}

/// The execution settings a deployment's environment can set, resolved before [`ExecutionContext`] is built.
#[derive(Debug)]
pub(crate) struct EnvironmentSettings {
    pub(crate) messages_gateway_tools: GatewayToolMap,
    pub(crate) messages_upstream_server_tools: UpstreamServerTools,
    pub(crate) messages_result_key: Option<MessagesResultKey>,
    pub(crate) streaming_timeout: Duration,
}

impl EnvironmentSettings {
    /// Reads `MESSAGES_GATEWAY_TOOL_ALIASES` and `MESSAGES_UPSTREAM_SERVER_TOOLS`, each before its value in `cfg`,
    /// then `AGENTIC_MESSAGES_RESULT_KEY` and `STREAMING_CHUNK_TIMEOUT_S`.
    fn from_env(cfg: &Config) -> Result<Self, Error> {
        let upstream_server_tools = std::env::var(UPSTREAM_SERVER_TOOLS_ENV).ok();
        Ok(Self {
            messages_gateway_tools: std::env::var(GATEWAY_TOOL_ALIASES_ENV)
                .ok()
                .as_deref()
                .or(cfg.tools.messages_gateway_tool_aliases.as_deref())
                .map(GatewayToolMap::from_env_str)
                .unwrap_or_default(),
            messages_upstream_server_tools: match upstream_server_tools
                .as_deref()
                .or(cfg.tools.messages_upstream_server_tools.as_deref())
            {
                Some(raw) => UpstreamServerTools::parse(raw).map_err(Error::Config)?,
                None => UpstreamServerTools::default(),
            },
            messages_result_key: MessagesResultKey::from_env().map_err(|error| Error::Config(error.to_string()))?,
            streaming_timeout: streaming_timeout_from_env(),
        })
    }
}

/// Default ceiling on serialized inbound request bytes, used for resolved file content when the
/// server does not supply its own limit.
pub const DEFAULT_MAX_REQUEST_BODY_SIZE_BYTES: usize = 10 * 1024 * 1024;

/// Default streaming chunk timeout when `STREAMING_CHUNK_TIMEOUT_S` is unset or
/// unparseable. Generous to accommodate long-prefill / high-TTFT workloads.
pub const DEFAULT_STREAMING_TIMEOUT: Duration = Duration::from_secs(600);

fn streaming_timeout_from_env() -> Duration {
    parse_streaming_timeout(std::env::var("STREAMING_CHUNK_TIMEOUT_S").ok().as_deref())
}

/// Parse a `STREAMING_CHUNK_TIMEOUT_S` value into a chunk timeout.
///
/// Falls back to [`DEFAULT_STREAMING_TIMEOUT`] when the value is absent or not a
/// valid non-negative integer. A value of `0` yields `Duration::ZERO`, which
/// disables the per-chunk timeout.
fn parse_streaming_timeout(value: Option<&str>) -> Duration {
    value
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(DEFAULT_STREAMING_TIMEOUT, Duration::from_secs)
}

fn database_open_error(database_backend: DatabaseBackend, error: &sqlx::Error) -> Error {
    let category = match error {
        sqlx::Error::Configuration(_) | sqlx::Error::InvalidArgument(_) => "configuration error".to_owned(),
        sqlx::Error::Database(database_error) => database_error
            .code()
            .filter(|code| code.len() <= 5 && code.bytes().all(|byte| byte.is_ascii_alphanumeric()))
            .map_or_else(
                || "database error".to_owned(),
                |code| format!("database error (SQLSTATE {code})"),
            ),
        sqlx::Error::Io(_) => "database I/O error".to_owned(),
        sqlx::Error::Tls(_) => "database TLS error".to_owned(),
        sqlx::Error::Protocol(_) => "database protocol error".to_owned(),
        sqlx::Error::PoolTimedOut => "connection pool timeout".to_owned(),
        sqlx::Error::PoolClosed => "connection pool closed".to_owned(),
        sqlx::Error::WorkerCrashed => "database worker crashed".to_owned(),
        sqlx::Error::Migrate(_) => "database migration error".to_owned(),
        _ => "database error".to_owned(),
    };
    let detail = redact_database_urls(&error.to_string());
    Error::Config(format!(
        "failed to open {} database: {category}: {detail}",
        database_backend.display_name()
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::{DEFAULT_STREAMING_TIMEOUT, database_open_error, parse_streaming_timeout};
    use crate::executor::messages_threads::MessagesThreadStore;
    use crate::storage::{DatabaseBackend, create_pool_with_schema};
    use crate::test_support::TestContext;

    #[test]
    fn streaming_timeout_parsing_covers_unset_invalid_zero_and_valid() {
        // Unset falls back to the default.
        assert_eq!(parse_streaming_timeout(None), DEFAULT_STREAMING_TIMEOUT);
        // Non-numeric and negative values are unparseable → default.
        assert_eq!(parse_streaming_timeout(Some("")), DEFAULT_STREAMING_TIMEOUT);
        assert_eq!(parse_streaming_timeout(Some("abc")), DEFAULT_STREAMING_TIMEOUT);
        assert_eq!(parse_streaming_timeout(Some("-1")), DEFAULT_STREAMING_TIMEOUT);
        // `0` disables the timeout.
        assert_eq!(parse_streaming_timeout(Some("0")), Duration::ZERO);
        // A valid value is honored.
        assert_eq!(parse_streaming_timeout(Some("30")), Duration::from_secs(30));
    }

    #[test]
    fn database_errors_are_actionable_without_exposing_credentials() {
        let database_url = "postgresql://agentic-api:super'secret@postgres.example.com/agentic_api";
        let backend = DatabaseBackend::from_url(database_url).expect("valid PostgreSQL URL");
        let tls_error = sqlx::Error::Tls(Box::new(std::io::Error::other(format!(
            "{database_url} certificate verify failed"
        ))));
        let pool_error = sqlx::Error::PoolTimedOut;
        let tls_message = database_open_error(backend, &tls_error).to_string();
        let pool_message = database_open_error(backend, &pool_error).to_string();

        assert!(tls_message.contains("database TLS error"));
        assert!(tls_message.contains("certificate verify failed"));
        assert!(tls_message.contains("postgresql://[redacted]"));
        assert_eq!(
            pool_message,
            "failed to open PostgreSQL database: connection pool timeout: \
             pool timed out while waiting for an open connection"
        );
        assert!(!tls_message.contains("super-secret"));
        assert!(!tls_message.contains("secret"));
        assert!(!tls_message.contains("agentic-api"));
        assert_ne!(tls_message, pool_message);

        let mysql_error = sqlx::Error::Io(std::io::Error::other(
            "mysql://gateway:mysql-secret@mysql.example.com/agentic_api refused",
        ));
        let mysql_message = database_open_error(DatabaseBackend::Other, &mysql_error).to_string();
        assert!(mysql_message.contains("mysql://[redacted]"));
        assert!(!mysql_message.contains("mysql-secret"));

        let short_postgres_url = "postgres://gateway:postgres-secret@postgres.example.com/agentic_api";
        let short_postgres_error = sqlx::Error::Io(std::io::Error::other(format!("{short_postgres_url} refused")));
        let short_postgres_backend = DatabaseBackend::from_url(short_postgres_url).expect("valid PostgreSQL URL");
        let short_postgres_message = database_open_error(short_postgres_backend, &short_postgres_error).to_string();
        assert!(short_postgres_message.contains("failed to open PostgreSQL database"));
        assert!(short_postgres_message.contains("postgres://[redacted]"));
        assert!(!short_postgres_message.contains("postgres-secret"));
    }

    #[test]
    fn uppercase_database_urls_are_classified_and_redacted() {
        let database_url = "POSTGRESQL://gateway:postgres-secret@postgres.example.com/agentic_api";
        let error = sqlx::Error::Io(std::io::Error::other(format!("{database_url} refused")));
        let backend = DatabaseBackend::from_url(database_url).expect("valid uppercase PostgreSQL URL");
        let message = database_open_error(backend, &error).to_string();

        assert!(message.contains("failed to open PostgreSQL database"));
        assert!(message.contains("postgresql://[redacted]"));
        assert!(!message.contains("postgres-secret"));
    }

    #[tokio::test]
    async fn storage_readiness_is_bounded_by_the_probe_timeout() {
        let pool = create_pool_with_schema(Some("sqlite://?mode=memory"))
            .await
            .expect("create single-connection pool");
        let held_connection = pool.acquire().await.expect("hold the only connection");
        let mut context = TestContext::new("http://localhost:8000").build().await;
        context.messages_threads = MessagesThreadStore::new(Arc::clone(&pool));
        context.storage_pool = Some(pool.clone());

        assert!(!context.storage_ready(Duration::from_millis(10)).await);
        drop(held_connection);
        assert!(context.storage_ready(Duration::from_secs(1)).await);
    }

    #[tokio::test]
    async fn storage_readiness_rejects_missing_persistence_tables() {
        let pool = create_pool_with_schema(Some("sqlite://?mode=memory"))
            .await
            .expect("create persistence pool");
        let mut context = TestContext::new("http://localhost:8000").build().await;
        context.messages_threads = MessagesThreadStore::new(Arc::clone(&pool));
        context.storage_pool = Some(pool.clone());
        assert!(context.storage_ready(Duration::from_secs(1)).await);

        sqlx::query("DROP TABLE responses")
            .execute(pool.as_ref())
            .await
            .expect("drop persistence table");

        assert!(!context.storage_ready(Duration::from_secs(1)).await);
    }

    #[tokio::test]
    async fn storage_readiness_rejects_read_only_persistence() {
        let pool = create_pool_with_schema(Some("sqlite://?mode=memory"))
            .await
            .expect("create persistence pool");
        let mut context = TestContext::new("http://localhost:8000").build().await;
        context.messages_threads = MessagesThreadStore::new(Arc::clone(&pool));
        context.storage_pool = Some(pool.clone());
        assert!(context.storage_ready(Duration::from_secs(1)).await);

        sqlx::query("PRAGMA query_only = ON")
            .execute(pool.as_ref())
            .await
            .expect("make persistence read-only");

        assert!(!context.storage_ready(Duration::from_secs(1)).await);
    }

    #[tokio::test]
    async fn storage_readiness_rolls_back_probe_rows() {
        let pool = create_pool_with_schema(Some("sqlite://?mode=memory"))
            .await
            .expect("create persistence pool");

        crate::storage::schema::verify_persistence_writable(pool.as_ref())
            .await
            .expect("run functional persistence probe");
        for table in ["conversations", "items", "responses"] {
            let row_count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(pool.as_ref())
                .await
                .expect("count persistence rows");
            assert_eq!(row_count, 0, "readiness probe leaked a row into {table}");
        }
    }
}
