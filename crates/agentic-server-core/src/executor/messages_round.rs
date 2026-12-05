//! Pure, shared orchestration policy for a completed Messages inference round.
//! Transport and ingestion establish completion before asking for a decision;
//! budget admission, execution, history and client delivery keep their owners.

use serde_json::Value;

use super::messages_context::MessagesRequestContext;
use super::{ExecutorError, ExecutorResult};
use crate::tool::ToolRegistry;
use crate::types::messages::GatewayToolMap;
use crate::types::messages::tool_call::MessagesToolInputError;

/// Only model-emitted `tool_use` blocks participate in the gateway tool loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RoundBlockKind {
    Other,
    ClientTool,
    GatewayTool,
    McpTool,
}

impl RoundBlockKind {
    pub(super) fn classify(block: &Value, registry: &ToolRegistry, map: &GatewayToolMap) -> Self {
        if block["type"] != "tool_use" {
            return Self::Other;
        }
        let name = block["name"].as_str().unwrap_or_default();
        if registry.mcp_tool(name).is_some() {
            Self::McpTool
        } else if registry.is_gateway_owned_name(map.canonical_executor(name).unwrap_or(name)) {
            Self::GatewayTool
        } else {
            Self::ClientTool
        }
    }

    pub(super) fn is_gateway(self) -> bool {
        matches!(self, Self::GatewayTool | Self::McpTool)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MessagesRoundDecision {
    ContinueGateway,
    ReturnClient,
    ReturnClientWithPendingMcp,
    Finish,
}

impl MessagesRoundDecision {
    pub(super) fn has_pending_mcp(self) -> bool {
        self == Self::ReturnClientWithPendingMcp
    }

    pub(super) fn shows_terminal_mcp(self) -> bool {
        matches!(self, Self::ReturnClientWithPendingMcp | Self::Finish)
    }

    /// Preserve unknown or truncated stops. Only vLLM's `end_turn` on a client
    /// call needs repairing to tell the client to supply a `tool_result`.
    pub(super) fn visible_stop_reason(self, original: Option<&str>) -> Option<&str> {
        match self {
            Self::ReturnClient | Self::ReturnClientWithPendingMcp if original == Some("end_turn") => Some("tool_use"),
            Self::ContinueGateway | Self::ReturnClient | Self::ReturnClientWithPendingMcp | Self::Finish => original,
        }
    }
}

pub(super) fn decide_round<'a, 'input>(
    ctx: &MessagesRequestContext,
    stop_reason: Option<&str>,
    blocks: impl Iterator<Item = (RoundBlockKind, Option<&'a str>)> + Clone,
    mcp_inputs: impl Iterator<Item = Result<(), &'input MessagesToolInputError>>,
) -> ExecutorResult<MessagesRoundDecision> {
    if blocks.clone().any(|(kind, _)| kind == RoundBlockKind::ClientTool) {
        return Ok(
            if matches!(stop_reason, Some("tool_use" | "end_turn")) && validate_mcp_inputs(mcp_inputs, "pending")? {
                MessagesRoundDecision::ReturnClientWithPendingMcp
            } else {
                MessagesRoundDecision::ReturnClient
            },
        );
    }
    let mut gateway_names = blocks
        .filter(|(kind, _)| kind.is_gateway())
        .filter_map(|(_, name)| name)
        .peekable();
    if gateway_names.peek().is_some() && ctx.is_tool_call_stop(stop_reason, gateway_names) {
        validate_mcp_inputs(mcp_inputs, "upstream")?;
        Ok(MessagesRoundDecision::ContinueGateway)
    } else {
        Ok(MessagesRoundDecision::Finish)
    }
}

fn validate_mcp_inputs<'a>(
    inputs: impl Iterator<Item = Result<(), &'a MessagesToolInputError>>,
    context: &str,
) -> ExecutorResult<bool> {
    let mut has_mcp = false;
    for input in inputs {
        input
            .map_err(|error| ExecutorError::StreamError(format!("invalid arguments in {context} MCP call: {error}")))?;
        has_mcp = true;
    }
    Ok(has_mcp)
}

/// Whether a completed upstream round may seed another thread turn. Decide
/// from the original round before removing calls that the client cannot see.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ThreadRetention {
    Discard,
    Ready,
    Paused,
}

impl ThreadRetention {
    pub(super) fn for_response(stop_reason: Option<&str>, has_tool_call: bool, fallback: bool) -> Self {
        if fallback {
            return Self::Discard;
        }
        match stop_reason {
            Some("pause_turn") => Self::Paused,
            Some("end_turn" | "stop_sequence" | "tool_use") => Self::Ready,
            Some("max_tokens") if !has_tool_call => Self::Ready,
            _ => Self::Discard,
        }
    }
}
