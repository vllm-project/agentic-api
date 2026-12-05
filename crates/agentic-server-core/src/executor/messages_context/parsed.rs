//! Decode one retained JSON tree and admit fields owned by the selected Messages endpoint.

use serde::Deserialize;
use serde_json::Value;

use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::executor::messages_connector::{ConnectorMode, has_raw_mcp_servers};
use crate::executor::messages_request::declares_gateway_native_server_tool;
use crate::executor::messages_server_tools::replay::has_gateway_server_tool_blocks;
use crate::types::messages::parameters::McpServer;
use crate::types::messages::request::{MessagesCountTokensRequest, MessagesToolDeclarations};
use crate::types::messages::{GatewayToolMap, MessagesRequest, ToolParam, UpstreamServerTools, has_gateway_tool};

/// A typed Messages input paired with its lossless raw projection.
/// Private fields keep endpoint validation and the retained tree inseparable.
pub struct ParsedMessagesRequest<T = MessagesRequest> {
    pub(in crate::executor) typed: T,
    pub(super) raw: Value,
    pub(super) connector_mode: ConnectorMode,
}

impl std::fmt::Debug for ParsedMessagesRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParsedMessagesRequest")
            .field("model", &self.typed.model)
            .field("stream", &self.stream())
            .finish_non_exhaustive()
    }
}

impl ParsedMessagesRequest {
    /// Decode a generation request once, retaining unknown fields in its original tree.
    ///
    /// # Errors
    /// Returns a JSON error for a malformed generation request, including a missing `max_tokens`.
    pub fn parse(body: &[u8]) -> ExecutorResult<Self> {
        let raw = serde_json::from_slice(body).map_err(ExecutorError::JsonError)?;
        let typed = MessagesRequest::deserialize(&raw).map_err(ExecutorError::JsonError)?;
        Ok(Self::from_generation(typed, raw))
    }

    pub(super) fn from_generation(typed: MessagesRequest, raw: Value) -> Self {
        let connector_mode = generation_connector_mode(&typed);
        Self {
            typed,
            raw,
            connector_mode,
        }
    }

    /// Admit generation requests handled locally, preserving upstream validation for transparent proxy requests.
    ///
    /// # Errors
    /// Returns the parse error when a thread, gateway tool, or local replay request fails validation.
    pub fn parse_for_gateway(
        body: &[u8],
        gateway_map: &GatewayToolMap,
        upstream: &UpstreamServerTools,
    ) -> ExecutorResult<Option<Self>> {
        let Ok(raw) = serde_json::from_slice::<Value>(body) else {
            return Ok(None);
        };
        match MessagesRequest::deserialize(&raw) {
            Ok(typed) => {
                let parsed = Self::from_generation(typed, raw);
                let local = parsed.is_thread()
                    || has_gateway_tool(parsed.tools(), gateway_map, upstream)
                    || parsed.connector_mode != ConnectorMode::Passthrough;
                Ok(local.then_some(parsed))
            }
            Err(error) => {
                let declares_connector = ConnectorMode::probe_raw(&raw) != ConnectorMode::Passthrough;
                let declares_gateway_tool = MessagesToolDeclarations::deserialize(&raw).is_ok_and(|request| {
                    request.thread.is_some() || has_gateway_tool(request.tools.as_ref(), gateway_map, upstream)
                });
                if declares_connector || declares_gateway_tool {
                    Err(ExecutorError::JsonError(error))
                } else {
                    Ok(None)
                }
            }
        }
    }

    #[must_use]
    pub fn is_thread(&self) -> bool {
        self.typed.thread.is_some()
    }

    /// Refresh only fields changed by thread admission; other provider parameters retain their raw shapes.
    pub(in crate::executor) fn project_thread_history(&mut self) -> ExecutorResult<()> {
        let typed = &self.typed;
        let object = self
            .raw
            .as_object_mut()
            .ok_or_else(|| ExecutorError::InvalidRequest("expected Messages object".to_owned()))?;
        object.remove("thread");
        object.insert("messages".to_owned(), serde_json::to_value(&typed.messages)?);
        if let Some(system) = typed.system.as_ref() {
            object.insert("system".to_owned(), serde_json::to_value(system)?);
        } else {
            object.remove("system");
        }
        if let Some(tools) = typed.tools.as_ref() {
            object.insert("tools".to_owned(), serde_json::to_value(tools)?);
        } else {
            object.remove("tools");
        }
        // A continuation recovers toolsets and MCP history from its checkpoint.
        self.connector_mode = generation_connector_mode(typed);
        Ok(())
    }

    #[must_use]
    pub fn tools(&self) -> Option<&Vec<ToolParam>> {
        self.typed.tools.as_ref()
    }

    #[must_use]
    pub fn stream(&self) -> bool {
        self.typed.stream
    }
}

fn generation_connector_mode(request: &MessagesRequest) -> ConnectorMode {
    ConnectorMode::from_typed(
        request.tools.as_ref().map(Vec::as_slice),
        request.mcp_servers.as_ref().is_some_and(|servers| !servers.is_empty()),
        &request.messages,
    )
}

impl ParsedMessagesRequest<MessagesCountTokensRequest> {
    /// Admit local token counting without inventing generation fields or interpreting upstream-owned servers.
    pub(in crate::executor) fn parse_count_tokens(
        body: &[u8],
        upstream: &UpstreamServerTools,
    ) -> ExecutorResult<Option<Self>> {
        let Ok(raw) = serde_json::from_slice::<Value>(body) else {
            return Ok(None);
        };
        if raw.get("thread").is_some() {
            return Err(ExecutorError::InvalidRequest(
                "token counting does not support thread; send the full conversation".to_owned(),
            ));
        }
        // A plain function keeps its wire declaration even if generation would execute it as an alias.
        if ConnectorMode::probe_raw(&raw) == ConnectorMode::Passthrough
            && !declares_gateway_native_server_tool(&raw, upstream)
            && !has_gateway_server_tool_blocks(&raw)
        {
            return Ok(None);
        }
        let mut typed = MessagesCountTokensRequest::deserialize(&raw).map_err(ExecutorError::JsonError)?;
        // Provider-owned servers remain opaque even when native tools require local preparation.
        let connector_mode = ConnectorMode::from_typed(
            typed.tools.as_ref().map(Vec::as_slice),
            has_raw_mcp_servers(&raw),
            &typed.messages,
        );
        if connector_mode == ConnectorMode::Local {
            typed.mcp_servers =
                Option::<Vec<McpServer>>::deserialize(&raw["mcp_servers"]).map_err(ExecutorError::JsonError)?;
        }
        Ok(Some(Self {
            typed,
            raw,
            connector_mode,
        }))
    }
}
