//! Gateway lifecycle facts and bounded, advisory serving decisions.
//!
//! These are gateway contracts, not invented upstream request extensions.

use ServingLifecycleEvent as Event;
use serde::{Deserialize, Serialize};

/// Automatic serving policy. Explicit request priority always takes precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServingHintPolicy {
    Baseline,
    Lifecycle,
    /// Refine native retention after a function call using observed per-tool waits.
    HistoryOnly,
}

mod tool_waits;
pub use tool_waits::{ToolRetention, ToolTiming, ToolWaits};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServingWaitKind {
    GatewayTools,
    ClientTools,
    Mailbox,
}

/// Events are emitted by execution, never inferred from model prose.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServingLifecycleEvent {
    #[default]
    TaskStarted,
    InferenceStarted,
    GatewayToolsStarted,
    ClientToolsDispatched,
    ToolResultsReceived,
    MailboxWaitStarted,
    MailboxReady,
    TaskFinished,
    TaskInterrupted,
    TaskFailed,
    ContextReplaced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServingWait {
    pub kind: ServingWaitKind,
    pub started_ms: i64,
}

/// Small continuation state, bounded independently of history length and tool count.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServingLifecycleState {
    /// Refreshed from the live coordinator before each round; never a durable dependency.
    #[serde(skip)]
    pub parent_waiting: bool,
    pub wait: Option<ServingWait>,
    pub observed_tool_wait_ms: Option<u64>,
    pub tool_wait_samples: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_waits: Option<ToolWaits>,
    pub last_event: ServingLifecycleEvent,
    pub resumed: bool,
}

/// Retention duration is an intent for capable backends, not a promised KV lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ServingDecision {
    pub priority: i32,
    pub expected_tool_wait_ms: u64,
    pub retention_duration_ms: u64,
    pub resumed: bool,
}

impl ServingLifecycleState {
    /// Consume a real lifecycle transition. A clock discontinuity or an expired wait
    /// does not become a latency training sample. No call contents are retained here.
    pub fn observe(&mut self, event: ServingLifecycleEvent, now_ms: i64) {
        match event {
            Event::GatewayToolsStarted | Event::ClientToolsDispatched | Event::MailboxWaitStarted => {
                let kind = match event {
                    Event::GatewayToolsStarted => ServingWaitKind::GatewayTools,
                    Event::ClientToolsDispatched => ServingWaitKind::ClientTools,
                    _ => ServingWaitKind::Mailbox,
                };
                self.wait.get_or_insert(ServingWait {
                    kind,
                    started_ms: now_ms,
                });
                self.resumed = false;
            }
            Event::ToolResultsReceived | Event::MailboxReady => {
                if let Some(wait) = self.wait.take() {
                    if wait.kind != ServingWaitKind::Mailbox
                        && let Some(elapsed) = now_ms.checked_sub(wait.started_ms)
                        && let Ok(elapsed) = u64::try_from(elapsed)
                        && elapsed <= 3_600_000
                    {
                        // EWMA with alpha 1/4; bounded input prevents overflow.
                        self.observed_tool_wait_ms = Some(self.observed_tool_wait_ms.map_or(elapsed, |old| {
                            old.min(3_600_000).saturating_mul(3).saturating_add(elapsed) / 4
                        }));
                        self.tool_wait_samples = self.tool_wait_samples.saturating_add(1);
                    }
                    self.resumed = true;
                }
            }
            Event::TaskFinished | Event::TaskInterrupted | Event::TaskFailed => {
                self.wait = None;
                self.resumed = false;
            }
            // Compaction preserves unresolved calls and their actual wait interval.
            Event::ContextReplaced => self.resumed = false,
            Event::TaskStarted | Event::InferenceStarted => {}
        }
        if self.wait.is_none()
            && let Some(waits) = &mut self.tool_waits
        {
            waits.cancel();
        }
        self.last_event = event;
    }

    /// Start an assignment without inheriting another task's pending wait.
    pub fn restart(&mut self) {
        self.wait = None;
        self.resumed = false;
        if let Some(waits) = &mut self.tool_waits {
            waits.cancel();
        }
        self.last_event = ServingLifecycleEvent::TaskStarted;
    }

    /// Experimental reuse-time policy. Priority is 1..=100, with a ten-second
    /// reuse horizon; shorter observed waits preserve a larger share of the score.
    /// A parent dependency doubles that horizon. A ten-second prior is used until
    /// real wait samples exist. This score does not establish a retention lease.
    ///
    /// # Panics
    /// Only if the bounded priority calculation violates its 1..=100 invariant.
    #[must_use]
    pub fn decision(&self, policy: ServingHintPolicy, offers_tools: bool, parent_waiting: bool) -> ServingDecision {
        let expected = self.observed_tool_wait_ms.unwrap_or(10_000).min(3_600_000);
        let horizon = if parent_waiting { 20_000_u64 } else { 10_000 };
        let score = 100 * horizon / (horizon + expected);
        let priority = if policy == ServingHintPolicy::Baseline || !offers_tools {
            0
        } else {
            i32::try_from(score.max(1)).expect("score is between one and one hundred")
        };
        ServingDecision {
            priority,
            expected_tool_wait_ms: expected,
            retention_duration_ms: expected.saturating_mul(2).clamp(1_000, 60_000),
            resumed: self.resumed,
        }
    }
}

#[cfg(test)]
mod tests;
