//! Pure, shared orchestration policy for a completed Messages inference round.
//! Transport and ingestion establish completion before asking for a decision;
//! budget admission, execution, history and client delivery keep their owners.

use super::messages_context::MessagesRequestContext;
use super::{ExecutorError, ExecutorResult};
use crate::types::messages::tool_call::MessagesToolInputError;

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
    has_client_call: bool,
    gateway_names: impl Iterator<Item = &'a str>,
    mcp_inputs: impl Iterator<Item = Result<(), &'input MessagesToolInputError>>,
) -> ExecutorResult<MessagesRoundDecision> {
    if has_client_call {
        return Ok(
            if matches!(stop_reason, Some("tool_use" | "end_turn")) && validate_mcp_inputs(mcp_inputs, "pending")? {
                MessagesRoundDecision::ReturnClientWithPendingMcp
            } else {
                MessagesRoundDecision::ReturnClient
            },
        );
    }
    let mut gateway_names = gateway_names.peekable();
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
