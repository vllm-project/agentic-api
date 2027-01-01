//! Pure, shared orchestration policy for a completed Messages inference round.
//! Transport and ingestion establish completion before asking for a decision;
//! budget admission, execution, history and client delivery keep their owners.

use serde_json::Value;

use super::engine::MAX_GATEWAY_TOOL_ROUNDS;
use super::messages_context::MessagesRequestContext;
use super::{ExecutorError, ExecutorResult};
use crate::tool::messages::RoundBlockKind;
use crate::types::messages::tool_call::MessagesToolInputError;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MessagesRoundDecision {
    ContinueGateway,
    ReturnClient,
    ReturnClientWithPendingMcp,
    Finish,
    /// The round budget ran out after this round's calls ran; the client sends the turn back to continue.
    Pause,
}

impl MessagesRoundDecision {
    pub(super) fn has_pending_mcp(self) -> bool {
        self == Self::ReturnClientWithPendingMcp
    }

    pub(super) fn shows_terminal_mcp(self) -> bool {
        matches!(self, Self::ReturnClientWithPendingMcp | Self::Finish)
    }

    /// Preserve unknown or truncated stops. Two are rewritten: vLLM's `end_turn`
    /// on a client call becomes `tool_use`, so the client supplies a
    /// `tool_result`, and a paused turn's last tool stop becomes `pause_turn`.
    pub(super) fn apply_stop_reason(self, field: Option<&mut Value>) {
        if let Some(field) = field {
            let original = field.as_str();
            let visible = self.visible_stop_reason(original);
            if visible != original {
                *field = Value::from(visible);
            }
        }
    }

    pub(super) fn retention(self, original: Option<&str>, has_tool_call: bool, fallback: bool) -> ThreadRetention {
        ThreadRetention::for_response(self.visible_stop_reason(original).filter(|_| !fallback), has_tool_call)
    }

    fn visible_stop_reason(self, original: Option<&str>) -> Option<&str> {
        match self {
            Self::ReturnClient | Self::ReturnClientWithPendingMcp if original == Some("end_turn") => Some("tool_use"),
            Self::Pause => Some("pause_turn"),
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
    pub(super) fn for_response(stop_reason: Option<&str>, has_tool_call: bool) -> Self {
        match stop_reason {
            Some("pause_turn") => Self::Paused,
            Some("end_turn" | "stop_sequence" | "tool_use") => Self::Ready,
            Some("max_tokens") if !has_tool_call => Self::Ready,
            _ => Self::Discard,
        }
    }
}

pub(super) fn round_budget_message() -> String {
    format!("gateway tool loop exceeded {MAX_GATEWAY_TOOL_ROUNDS} rounds")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_takes_precedence_over_pause_turn() {
        assert_eq!(
            MessagesRoundDecision::Finish.retention(Some("pause_turn"), false, true),
            ThreadRetention::Discard
        );
    }
}
