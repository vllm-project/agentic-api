//! The connection to one MCP server, opened on first use and replaced once it is lost.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::OnceCell;

use super::{McpClient, McpError, McpServerEntry};

type ConnectAttempt = Arc<OnceCell<Result<Arc<McpClient>, Arc<McpError>>>>;

pub(crate) struct McpServerConnection {
    server_label: String,
    entry: McpServerEntry,
    propagate_trace_context: bool,
    latest_attempt: Mutex<ConnectAttempt>,
}

impl McpServerConnection {
    /// A server the operator configured, trusted with the caller's trace context and baggage.
    pub(crate) fn configured(server_label: String, entry: McpServerEntry) -> Self {
        Self {
            server_label,
            entry,
            propagate_trace_context: true,
            latest_attempt: Mutex::default(),
        }
    }

    pub(crate) fn declared(server_label: String, entry: McpServerEntry) -> Self {
        Self {
            server_label,
            entry,
            propagate_trace_context: false,
            latest_attempt: Mutex::default(),
        }
    }

    pub(crate) const fn entry(&self) -> &McpServerEntry {
        &self.entry
    }

    /// Never repeats a request that may have reached the server, because it may already have run.
    pub(super) async fn run<T, F>(&self, request: impl Fn(Arc<McpClient>) -> F) -> Result<T, Arc<McpError>>
    where
        F: Future<Output = Result<T, McpError>>,
    {
        let client = self.client().await?;
        match request(Arc::clone(&client)).await {
            Err(error) if error.is_undelivered() => {
                tracing::warn!(server_label = %self.server_label, %error, "MCP server unreachable; reconnecting");
                client.retire();
                request(self.client().await?).await
            }
            outcome => outcome,
        }
        .map_err(Arc::new)
    }

    /// Concurrent callers share one attempt and its outcome, so a failure is not retried once per waiting caller.
    async fn client(&self) -> Result<Arc<McpClient>, Arc<McpError>> {
        self.usable_attempt().get_or_init(|| self.connect()).await.clone()
    }

    async fn connect(&self) -> Result<Arc<McpClient>, Arc<McpError>> {
        match self.entry.connect(self.propagate_trace_context).await {
            Ok(client) => Ok(Arc::new(client)),
            Err(error) => {
                tracing::warn!(server_label = %self.server_label, %error, "failed to connect to MCP server");
                Err(Arc::new(error))
            }
        }
    }

    fn usable_attempt(&self) -> ConnectAttempt {
        let mut attempt = self.latest_attempt.lock().unwrap_or_else(PoisonError::into_inner);
        let is_spent = match attempt.get() {
            Some(Ok(client)) => client.is_lost(),
            Some(Err(_)) => true,
            None => false,
        };
        if is_spent {
            *attempt = ConnectAttempt::default();
        }
        Arc::clone(&attempt)
    }
}

#[cfg(test)]
#[path = "server_connection_tests.rs"]
mod tests;
