//! Test entry point to a response budget at the configured default ceiling.

use super::ExecutorResponseBudget;
use crate::config::DEFAULT_MAX_RETAINED_RESPONSE_BYTES;

/// A fresh budget with the default retained-response ceiling, as an unconfigured gateway gets.
pub(in crate::executor) fn test_budget() -> ExecutorResponseBudget {
    ExecutorResponseBudget::with_limit(DEFAULT_MAX_RETAINED_RESPONSE_BYTES)
}
