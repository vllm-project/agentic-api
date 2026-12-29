//! What a handler can execute with: schemas alone, a ready client, or a server connected on first use.

use std::future::Future;
use std::sync::Arc;

use super::{McpHandler, operation_error};
use crate::tool::ToolError;
use crate::tool::mcp::{McpClient, McpError, McpOperation, McpServerConnection};
use crate::types::tools::McpResultFormat;

pub(super) enum McpConnection {
    SpecOnly,
    Ready(Arc<McpClient>),
    Deferred(Arc<McpServerConnection>),
}

impl McpHandler {
    #[must_use]
    pub const fn discovered_tool_spec_only() -> Self {
        Self {
            result_format: McpResultFormat::Text,
            connection: McpConnection::SpecOnly,
        }
    }

    #[must_use]
    pub fn tool_call(client: Arc<McpClient>) -> Self {
        Self {
            result_format: McpResultFormat::Text,
            connection: McpConnection::Ready(client),
        }
    }

    pub(crate) fn deferred(server: Arc<McpServerConnection>) -> Self {
        Self {
            result_format: McpResultFormat::Text,
            connection: McpConnection::Deferred(server),
        }
    }
}

impl McpConnection {
    pub(super) async fn run<T, F>(
        &self,
        server_label: &str,
        operation: McpOperation,
        request: impl Fn(Arc<McpClient>) -> F,
    ) -> Result<T, ToolError>
    where
        F: Future<Output = Result<T, McpError>>,
    {
        let result = match self {
            Self::SpecOnly => {
                return Err(ToolError::Config(
                    "MCP tool spec-only handler cannot execute tools".to_owned(),
                ));
            }
            Self::Ready(client) => request(Arc::clone(client)).await.map_err(Arc::new),
            Self::Deferred(server) => server.run(request).await,
        };
        result.map_err(|error| operation_error(server_label, operation, &error))
    }
}
