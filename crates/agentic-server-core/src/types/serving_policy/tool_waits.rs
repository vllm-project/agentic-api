//! Per-conversation tool timing and bounded native retention decisions.
use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use super::{ServingDecision, ServingLifecycleState};

const MAX_TOOLS: usize = 16;
const MAX_SAMPLES: usize = 32;
const PRIOR_MS: u64 = 10_000;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolWaits {
    pending: Option<(String, String)>,
    samples: VecDeque<(String, VecDeque<u64>)>,
}

impl ToolWaits {
    /// Only an unambiguous single call can train a tool-specific timer.
    pub(crate) fn dispatch(&mut self, name: &str, call_id: &str) {
        self.pending = (name.len() <= 256 && call_id.len() <= 256 && !name.is_empty() && !call_id.is_empty())
            .then(|| (name.to_owned(), call_id.to_owned()));
    }

    pub(crate) fn cancel(&mut self) {
        self.pending = None;
    }

    pub(crate) fn resolve(&mut self, call_id: &str, elapsed: u64) {
        let Some((name, pending_id)) = self.pending.take() else {
            return;
        };
        if call_id != pending_id || !(1..=3_600_000).contains(&elapsed) {
            return;
        }
        let mut values = self
            .samples
            .iter()
            .position(|(key, _)| key == &name)
            .and_then(|i| self.samples.remove(i))
            .map(|(_, v)| v)
            .unwrap_or_default();
        if values.len() >= MAX_SAMPLES {
            values.pop_front();
        }
        values.push_back(elapsed);
        if self.samples.len() >= MAX_TOOLS {
            self.samples.pop_front();
        }
        self.samples.push_back((name, values));
    }
}

/// Snapshot of the observations available before generation.
#[derive(Debug, Default)]
pub struct ToolRetention {
    waits: ToolWaits,
    parent_waiting: bool,
    resumed: bool,
}

impl ServingLifecycleState {
    #[must_use]
    pub fn tool_retention(&self) -> ToolRetention {
        ToolRetention {
            waits: self.tool_waits.clone().unwrap_or_default(),
            parent_waiting: self.parent_waiting,
            resumed: self.resumed,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ToolTiming {
    pub samples: usize,
    pub median_ms: u64,
    pub p90_ms: u64,
}

impl ToolRetention {
    #[must_use]
    pub fn timing(&self, name: &str) -> ToolTiming {
        let Some((_, values)) = self.waits.samples.iter().find(|(key, v)| key == name && !v.is_empty()) else {
            return ToolTiming {
                samples: 0,
                median_ms: PRIOR_MS,
                p90_ms: PRIOR_MS,
            };
        };
        let mut sorted: Vec<_> = values.iter().copied().collect();
        sorted.sort_unstable();
        let n = sorted.len();
        ToolTiming {
            samples: n,
            median_ms: u64::midpoint(sorted[(n - 1) / 2], sorted[n / 2]),
            p90_ms: sorted[(9 * n).div_ceil(10) - 1],
        }
    }

    /// Rank short waits using the lifecycle score. The upper tail controls expiry.
    #[must_use]
    pub fn decision(&self, timing: ToolTiming) -> ServingDecision {
        let state = ServingLifecycleState {
            observed_tool_wait_ms: Some(timing.median_ms),
            parent_waiting: self.parent_waiting,
            resumed: self.resumed,
            ..ServingLifecycleState::default()
        };
        let mut decision = state.decision(true);
        decision.priority = (decision.priority + 10).min(100);
        decision.retention_duration_ms = timing.p90_ms.saturating_mul(2).clamp(1_000, 60_000);
        decision
    }
}
