//! Retained size of computer calls, and the bytes a screenshot gives back when the model is no longer sent it.

use std::sync::atomic::Ordering;

use super::{ExecutorResponseBudget, RETAINED_CONTAINER_OVERHEAD_BYTES, RetainedSize, opt_len, sum_retained};
use crate::types::io::{ComputerAction, ComputerCall, ComputerCallOutputMessage, ComputerPoint};

impl ExecutorResponseBudget {
    /// Gives back `bytes` charged for screenshots the request no longer keeps: the model is not sent them again.
    pub(in crate::executor) fn release(&self, bytes: usize) {
        let _ = self.used.fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
            Some(used.saturating_sub(bytes))
        });
    }
}

impl RetainedSize for ComputerAction {
    fn retained_bytes(&self) -> usize {
        let keys = |keys: &Option<Option<Vec<String>>>| {
            keys.as_ref().and_then(Option::as_ref).map_or(0, |keys| {
                keys.iter()
                    .map(|key| RETAINED_CONTAINER_OVERHEAD_BYTES + key.len())
                    .sum()
            })
        };
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + match self {
                Self::Click { keys: held, .. }
                | Self::DoubleClick { keys: held, .. }
                | Self::Move { keys: held, .. }
                | Self::Scroll { keys: held, .. } => keys(held),
                Self::Drag { path, keys: held } => path.len() * std::mem::size_of::<ComputerPoint>() + keys(held),
                Self::Keypress { keys: pressed } => pressed
                    .iter()
                    .map(|key| RETAINED_CONTAINER_OVERHEAD_BYTES + key.len())
                    .sum(),
                Self::Type { text } => text.len(),
                Self::Screenshot | Self::Wait => 0,
            }
    }
}

impl RetainedSize for ComputerCall {
    fn retained_bytes(&self) -> usize {
        let extras = self
            .extra
            .iter()
            .map(|(key, value)| key.len() + value.retained_bytes())
            .sum::<usize>();
        let checks = self.pending_safety_checks.as_ref().map_or(0, |checks| {
            checks
                .iter()
                .map(|check| {
                    RETAINED_CONTAINER_OVERHEAD_BYTES
                        + check.id.len()
                        + opt_len(check.code.as_ref())
                        + opt_len(check.message.as_ref())
                })
                .sum()
        });
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + self.agent.retained_bytes()
            + opt_len(self.id.as_ref())
            + self.call_id.len()
            + self.actions.as_ref().map_or(0, sum_retained)
            + checks
            + extras
    }
}

impl RetainedSize for ComputerCallOutputMessage {
    fn retained_bytes(&self) -> usize {
        let extras = self
            .extra
            .iter()
            .map(|(key, value)| key.len() + value.retained_bytes())
            .sum::<usize>();
        let checks = self.acknowledged_safety_checks.as_ref().map_or(0, |checks| {
            checks
                .iter()
                .map(|check| {
                    RETAINED_CONTAINER_OVERHEAD_BYTES
                        + check.id.len()
                        + opt_len(check.code.as_ref())
                        + opt_len(check.message.as_ref())
                })
                .sum()
        });
        RETAINED_CONTAINER_OVERHEAD_BYTES
            + opt_len(self.id.as_ref())
            + self.call_id.len()
            + self.output.image().retained_bytes()
            + checks
            + extras
    }
}
