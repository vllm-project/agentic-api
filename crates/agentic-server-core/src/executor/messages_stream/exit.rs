//! Failure exits for the Messages stream loop.
//!
//! A round that ends in an error still made one upstream call, so the counters
//! it reported before failing belong in the per-call token metric even though
//! the client receives no terminal `usage`.

use super::MessagesStreamAccumulator;
use crate::executor::request::ExecutionContext;
use crate::executor::telemetry::{Api, ExecutionSpan, FailureCategory};

/// Record the current round's own token usage.
pub(super) fn record_round_usage(exec_ctx: &ExecutionContext, acc: &MessagesStreamAccumulator) {
    let (input_tokens, output_tokens) = acc.usage.round_tokens();
    exec_ctx
        .metrics
        .record_token_usage(Api::Messages, input_tokens, output_tokens);
}

/// Fail the execution for a round-level error and record the usage it observed.
pub(super) fn fail_round(
    execution: &mut ExecutionSpan,
    category: FailureCategory,
    exec_ctx: &ExecutionContext,
    acc: &MessagesStreamAccumulator,
) {
    execution.failed_with(category);
    execution.delivered();
    record_round_usage(exec_ctx, acc);
}
