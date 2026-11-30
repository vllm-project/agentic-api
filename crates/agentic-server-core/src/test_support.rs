//! Test-only construction of an [`ExecutionContext`].
//!
//! Compiled for this crate's unit tests and behind the off-by-default `test-support` feature, which the workspace's
//! integration tests and benches enable. Not part of the gateway's runtime API.

use std::sync::Arc;

use crate::config::{Config, PostgresConfig, ResponsesConfig, SqliteConfig, ToolRuntimeConfig};
use crate::executor::messages_threads::MessagesThreadStore;
use crate::executor::request::DEFAULT_STREAMING_TIMEOUT;
use crate::executor::telemetry::ExecutorMetrics;
use crate::executor::{
    ConversationHandler, DEFAULT_MAX_REQUEST_BODY_SIZE_BYTES, ExecutionContext, FileHandler, MessagesResultKey,
    ResponseHandler,
};
use crate::storage::{ConversationStore, ResponseStore};
use crate::tool::{GatewayExecutorRegistration, GatewayExecutors};
use crate::types::file_search::FileSearchConfig;
use crate::types::messages::{GatewayToolMap, UpstreamServerTools};
use crate::types::model_capabilities::ModelCapabilities;

/// Builds an [`ExecutionContext`] for a test through [`ExecutionContext::from_config`].
///
/// Unless a test asks otherwise, the context has disabled conversation and response stores, no storage pool, a
/// disabled Messages thread store, no file store, the default gateway executors, and default Messages settings and
/// streaming timeout. `build` overwrites the Messages settings, the result key and the streaming timeout that
/// `from_config` read from the environment, so their values never reach a test; `from_config` still validates them,
/// and the MCP allowed hosts still come from `AGENTIC_MCP_ALLOWED_HOSTS`.
#[must_use = "call `build` to construct the execution context"]
pub struct TestContext {
    config: Config,
    conv_handler: ConversationHandler,
    resp_handler: ResponseHandler,
    client: Option<Arc<reqwest::Client>>,
    gateway_executors: Vec<GatewayExecutorRegistration>,
    messages_result_key: Option<MessagesResultKey>,
    metrics: Option<ExecutorMetrics>,
}

impl TestContext {
    /// Starts a context whose inference upstream is `llm_base_url`.
    pub fn new(llm_base_url: impl Into<String>) -> Self {
        Self {
            config: Config {
                llm_api_base: llm_base_url.into(),
                openai_api_key: None,
                llm_ready_timeout_s: 5.0,
                llm_ready_interval_s: 0.1,
                skip_llm_ready_check: true,
                db_url: Some("sqlite://?mode=memory".to_owned()),
                postgres: PostgresConfig::default(),
                sqlite: SqliteConfig::default(),
                max_request_body_size: DEFAULT_MAX_REQUEST_BODY_SIZE_BYTES,
                tools: ToolRuntimeConfig {
                    // Never written: `build` drops the file store. Set so the build does not resolve the
                    // Agentic API home from the environment.
                    file_search: FileSearchConfig {
                        files_storage_dir: Some(std::env::temp_dir()),
                        ..FileSearchConfig::default()
                    },
                    ..ToolRuntimeConfig::default()
                },
                responses: ResponsesConfig::default(),
                model_capabilities: ModelCapabilities::default(),
            },
            conv_handler: ConversationHandler::new(ConversationStore::disabled()),
            resp_handler: ResponseHandler::new(ResponseStore::disabled()),
            client: None,
            gateway_executors: Vec::new(),
            messages_result_key: None,
            metrics: None,
        }
    }

    /// Uses these conversation and response handlers instead of disabled stores.
    pub fn handlers(mut self, conv_handler: ConversationHandler, resp_handler: ResponseHandler) -> Self {
        self.conv_handler = conv_handler;
        self.resp_handler = resp_handler;
        self
    }

    /// Uses this HTTP client for inference and the gateway executors instead of the one `from_config` builds.
    pub fn client(mut self, client: Arc<reqwest::Client>) -> Self {
        self.client = Some(client);
        self
    }

    pub fn responses_config(mut self, responses_config: ResponsesConfig) -> Self {
        self.config.responses = responses_config;
        self
    }

    pub fn model_capabilities(mut self, model_capabilities: ModelCapabilities) -> Self {
        self.config.model_capabilities = model_capabilities;
        self
    }

    /// Registers a gateway executor after the default ones, replacing a default of the same kind.
    pub fn gateway_executor(mut self, executor: impl Into<GatewayExecutorRegistration>) -> Self {
        self.gateway_executors.push(executor.into());
        self
    }

    pub fn metrics(mut self, metrics: ExecutorMetrics) -> Self {
        self.metrics = Some(metrics);
        self
    }

    pub fn messages_result_key(mut self, key: MessagesResultKey) -> Self {
        self.messages_result_key = Some(key);
        self
    }

    /// Builds the context.
    ///
    /// # Panics
    ///
    /// Panics when [`ExecutionContext::from_config`] fails, for example when `MESSAGES_UPSTREAM_SERVER_TOOLS` is
    /// exported with a malformed value or `AGENTIC_MESSAGES_RESULT_KEY` with a secret that is too short.
    pub async fn build(self) -> ExecutionContext {
        let mut context = ExecutionContext::from_config(&self.config)
            .await
            .expect("test execution context");
        if let Some(client) = self.client {
            context.client = client;
        }
        // `from_config` registers file search on its own database; a test context has no file store.
        context.gateway_executors = GatewayExecutors::from_config(Arc::clone(&context.client), &self.config.tools)
            .expect("default gateway tool configuration is valid");
        for executor in self.gateway_executors {
            context.gateway_executors.insert(executor);
        }
        context.file_handler = FileHandler::default();
        context.conv_handler = self.conv_handler;
        context.resp_handler = self.resp_handler;
        context.messages_threads = MessagesThreadStore::default();
        context.detach_storage_pool();
        context.messages_gateway_tools = GatewayToolMap::default();
        context.messages_upstream_server_tools = UpstreamServerTools::default();
        context.set_messages_result_key(self.messages_result_key);
        context.streaming_timeout = DEFAULT_STREAMING_TIMEOUT;
        if let Some(metrics) = self.metrics {
            context.metrics = metrics;
        }
        context
    }
}
