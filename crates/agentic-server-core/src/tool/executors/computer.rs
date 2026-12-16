//! Gateway-executed computer use in the shared executors: the operator's browser pool, the Files API for screenshots
//! kept as files, and the response a request-scoped copy binds its browser session to.

use std::sync::Arc;
use std::time::Duration;

use super::GatewayExecutors;
use crate::config::ComputerConfig;
use crate::tool::computer::cdp_settings;
use crate::tool::computer::executor::{ComputerExecutionParams, ComputerExecutor};
use crate::tool::computer::lease::{ComputerScope, ComputerSessionHold};
use crate::tool::computer::pool::SessionPool;
use crate::tool::file_search::FileSearchService;
use crate::tool::handler::ToolError;
use crate::types::tools::{ComputerScreenshotRetention, ComputerToolParam};
use crate::utils::uuid7_str;

/// Time one browser command may take.
const CDP_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

/// The computer part of [`GatewayExecutors`].
#[derive(Clone, Default)]
pub(super) struct ComputerExecutors {
    /// Present when the operator configured a browser.
    executor: Option<Arc<ComputerExecutor>>,
    /// The Files API, for `"screenshot": "file"`.
    files: Option<FileSearchService>,
    /// The response this request-scoped copy serves; its calls share one browser session.
    scope: Option<ComputerScope>,
}

impl ComputerExecutors {
    pub(super) fn from_config(client: &Arc<reqwest::Client>, config: &ComputerConfig) -> Result<Self, ToolError> {
        config
            .validate()
            .map_err(|error| ToolError::Config(error.to_string()))?;
        let Some(settings) = cdp_settings(config, CDP_COMMAND_TIMEOUT)? else {
            return Ok(Self::default());
        };
        tracing::warn!(
            "computer browser configured: allowed_domains filters the HTTP(S) requests of its pages, frames, and \
             workers, not WebSocket or WebRTC traffic, speculation-rules prefetches, or what a shared worker sends \
             before it is closed; restrict the browser's own network egress to the allowed hosts"
        );
        if config.sends_token_in_plaintext() {
            tracing::warn!(
                "computer auth token is sent unencrypted: the browser endpoint is ws or http off this machine"
            );
        }
        let pool = SessionPool::new(settings, config, Arc::clone(client));
        Ok(Self {
            executor: Some(Arc::new(ComputerExecutor::new(pool))),
            ..Self::default()
        })
    }

    /// Whether the operator configured a browser.
    pub(super) const fn is_enabled(&self) -> bool {
        self.executor.is_some()
    }

    /// A gateway-executed declaration needs a configured browser, and `"screenshot": "file"` needs the Files API.
    pub(super) fn validate_declaration(&self, param: &ComputerToolParam) -> Result<(), ToolError> {
        if !param.is_server_executed() {
            return Ok(());
        }
        if self.executor.is_none() {
            return Err(computer_unavailable_error());
        }
        if param.screenshot_retention() == ComputerScreenshotRetention::File && self.files.is_none() {
            return Err(ToolError::Config(
                "computer tool \"screenshot\": \"file\" requires the Files API, which this gateway has not configured"
                    .to_owned(),
            ));
        }
        Ok(())
    }
}

impl GatewayExecutors {
    /// Lets gateway-executed computer calls keep screenshots through the Files API.
    pub fn set_computer_files(&mut self, files: FileSearchService) {
        self.computer.files = Some(files);
    }

    /// Binds this request-scoped copy's computer calls to one response's browser session.
    pub(crate) fn bind_computer_scope(&mut self, scope: ComputerScope) {
        self.computer.scope = Some(scope);
    }

    /// The request's hold on its response's browser session, for a request that declares a gateway-executed
    /// computer; none when this gateway has no browser or no scope is bound.
    pub(crate) fn hold_computer_session(&self) -> ComputerSessionHold {
        match (&self.computer.executor, &self.computer.scope) {
            (Some(executor), Some(scope)) => ComputerSessionHold::new(executor.pool().lease(scope.clone())),
            _ => ComputerSessionHold::default(),
        }
    }

    /// Records that a response was stored, or kept in a WebSocket session, so a later request can continue it: its
    /// browser session, or its predecessor's when it did not use the browser, is kept for that continuation. A
    /// response that is never committed leaves the session to a retry against its predecessor.
    pub fn commit_computer_session(&self, response_id: &str, predecessor: Option<&str>) {
        if let Some(executor) = &self.computer.executor {
            executor.pool().commit(response_id, predecessor);
        }
    }

    /// The executor and the request's binding for a gateway-executed declaration.
    pub(crate) fn computer_binding(
        &self,
        param: &ComputerToolParam,
    ) -> Result<(Arc<ComputerExecutor>, ComputerExecutionParams), ToolError> {
        self.computer.validate_declaration(param)?;
        let executor = self.computer.executor.clone().ok_or_else(computer_unavailable_error)?;
        // A registry built outside a response (a token count, an embedder) gets a session no continuation can find.
        let scope = self.computer.scope.clone().unwrap_or_else(|| ComputerScope {
            response_id: uuid7_str("resp_"),
            predecessor: None,
            keep: false,
        });
        let lease = executor.pool().lease(scope);
        let params = ComputerExecutionParams {
            lease,
            retention: param.screenshot_retention(),
            files: self.computer.files.clone(),
        };
        Ok((executor, params))
    }

    /// Closes every browser session, idle or still leased, and stops their reaper.
    pub async fn shutdown_computer(&self) {
        if let Some(executor) = &self.computer.executor {
            executor.pool().shutdown().await;
        }
    }
}

/// The error for a gateway-executed computer declaration on a gateway with no browser configured.
pub(crate) fn computer_unavailable_error() -> ToolError {
    ToolError::Config(
        "computer \"execution\": \"server\" is not available: this gateway has no browser configured".to_owned(),
    )
}
