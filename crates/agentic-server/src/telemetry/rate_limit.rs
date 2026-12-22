//! Rate-limiter metrics: requests decided without the shared database.
//!
//! The decision is the only attribute, so a caller can never become a dimension.

use opentelemetry::metrics::{Counter, Meter};
use opentelemetry::{KeyValue, global};

const INSTRUMENTATION_SCOPE: &str = "agentic_server";
const DECISION: &str = "agentic.rate_limit.decision";

/// Instruments shared by every request the rate limiter charges; cheap to clone.
#[derive(Debug, Clone)]
pub struct RateLimitMetrics {
    store_failures: Counter<u64>,
}

impl RateLimitMetrics {
    #[must_use]
    pub fn new(meter: &Meter) -> Self {
        Self {
            store_failures: meter
                .u64_counter("agentic.rate_limit.store.failures")
                .with_unit("{request}")
                .with_description(
                    "Requests the database rate-limit backend could not charge because the database failed or did \
                     not answer in time, by the failure mode's decision.",
                )
                .build(),
        }
    }

    /// Instruments bound to the globally registered meter provider; no-ops
    /// when none is installed.
    #[must_use]
    pub fn from_global() -> Self {
        Self::new(&global::meter(INSTRUMENTATION_SCOPE))
    }

    /// Count one request the failure mode admitted or rejected.
    pub(crate) fn record_store_failure(&self, admitted: bool) {
        let decision = if admitted { "admitted" } else { "rejected" };
        self.store_failures.add(1, &[KeyValue::new(DECISION, decision)]);
    }
}
