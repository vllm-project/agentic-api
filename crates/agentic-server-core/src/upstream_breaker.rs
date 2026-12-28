//! Opt-in circuit breaker for the configured inference upstream.
//!
//! The breaker decides before a request is sent. It opens after
//! `failure_threshold` consecutive failures within `window` and then rejects
//! every request for `open_duration`. The next request after that is a probe:
//! a success closes the circuit and a failure reopens it. While the probe is in
//! flight every other request is rejected; once it has run for `open_duration`
//! one more probe is admitted, so a slow probe does not hold the circuit, and
//! the earlier probe's outcome still counts when it arrives. At most
//! `MAX_RECOVERY_PROBES` are in flight in one half-open period; further
//! requests are rejected until one ends.
//!
//! An outcome is settled when the response headers arrive. A failure is a
//! connect error, a timeout, or a status in `failure_statuses`; a success is a
//! `2xx` or `3xx`. Any other status, any other send error (such as a client
//! upload that failed), a timeout while waiting on a client's upload, and a
//! request dropped before its headers arrived leave the circuit as it is. A
//! stream that fails after its headers is not an input.
//! The state is per process and covers the one configured upstream.

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use http::StatusCode;
use opentelemetry::KeyValue;
use opentelemetry::global;
use opentelemetry::metrics::{Counter, Meter, UpDownCounter};
use tokio::time::Instant;
use tracing::{info, warn};

use crate::config::{FailureStatuses, UpstreamBreakerConfig};
use crate::executor::telemetry::metrics::INSTRUMENTATION_SCOPE;
use crate::utils::http::retry_after_seconds;

const ATTR_CIRCUIT_STATE: &str = "agentic.circuit.state";
/// Probes that may be in flight at once while the circuit is half-open.
const MAX_RECOVERY_PROBES: u32 = 3;

/// The shared breaker for one upstream; cheap to clone. The default admits
/// every request and records nothing.
#[derive(Clone, Default)]
pub struct UpstreamBreaker {
    inner: Option<Arc<Inner>>,
}

impl std::fmt::Debug for UpstreamBreaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpstreamBreaker")
            .field("enabled", &self.inner.is_some())
            .finish()
    }
}

/// A request refused because the circuit is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "the upstream circuit is open and the request was not sent; retry after {} seconds",
    retry_after_seconds(*.retry_after)
)]
pub struct UpstreamRejected {
    retry_after: Duration,
}

impl UpstreamRejected {
    /// How long until the breaker admits another request.
    #[must_use]
    pub const fn retry_after(&self) -> Duration {
        self.retry_after
    }
}

/// Permission to send one request. Settle it when the response headers
/// arrive; dropping it unsettled leaves the circuit as it is.
#[must_use = "settle the permit with the request's outcome"]
pub(crate) struct UpstreamPermit {
    admitted: Option<(Arc<Inner>, Ticket)>,
}

/// What an admitted request's outcome applies to: the generation that
/// admitted it and, for a probe, the deadline it was admitted with.
#[derive(Debug, Clone, Copy)]
struct Ticket {
    generation: u64,
    probe_deadline: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Success,
    Failure,
    Neutral,
}

/// A circuit state, as reported by the metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CircuitState {
    Closed,
    Open,
    HalfOpen,
}

impl CircuitState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Open => "open",
            Self::HalfOpen => "half_open",
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Phase {
    /// `failures` consecutive failures, the first at `since`.
    Closed {
        failures: u32,
        since: Instant,
    },
    Open {
        until: Instant,
    },
    /// The latest probe, if any, holds the slot until `probe_deadline`;
    /// `probes` are still in flight.
    HalfOpen {
        probe_deadline: Option<Instant>,
        probes: u32,
    },
}

impl Phase {
    const fn state(self) -> CircuitState {
        match self {
            Self::Closed { .. } => CircuitState::Closed,
            Self::Open { .. } => CircuitState::Open,
            Self::HalfOpen { .. } => CircuitState::HalfOpen,
        }
    }
}

/// The phase and its generation. Every transition starts a new generation,
/// and an outcome only counts in the generation that admitted its request.
#[derive(Debug)]
struct State {
    phase: Phase,
    generation: u64,
}

type Transition = (CircuitState, CircuitState);

struct Inner {
    failure_threshold: NonZeroU32,
    window: Duration,
    open_duration: Duration,
    failure_statuses: FailureStatuses,
    state: Mutex<State>,
    metrics: BreakerMetrics,
}

impl UpstreamBreaker {
    /// A breaker for `config`, recording to the global meter provider;
    /// disabled when no failure threshold is configured.
    #[must_use]
    pub fn new(config: UpstreamBreakerConfig) -> Self {
        Self::with_meter(config, &global::meter(INSTRUMENTATION_SCOPE))
    }

    pub(crate) fn with_meter(config: UpstreamBreakerConfig, meter: &Meter) -> Self {
        let inner = config.failure_threshold.map(|failure_threshold| {
            Arc::new(Inner {
                failure_threshold,
                window: config.window,
                open_duration: config.open_duration,
                failure_statuses: config.failure_statuses,
                state: Mutex::new(State {
                    phase: Phase::Closed {
                        failures: 0,
                        since: Instant::now(),
                    },
                    generation: 0,
                }),
                metrics: BreakerMetrics::new(meter),
            })
        });
        Self { inner }
    }

    /// Admit one request, or refuse it while the circuit is open or its probe
    /// is in flight.
    ///
    /// # Errors
    /// Returns [`UpstreamRejected`] with the time until the breaker admits
    /// another request.
    pub(crate) fn admit(&self) -> Result<UpstreamPermit, UpstreamRejected> {
        let Some(inner) = &self.inner else {
            return Ok(UpstreamPermit { admitted: None });
        };
        let (admitted, transition) = inner.lock().admit(Instant::now(), inner.open_duration);
        inner.observe(transition);
        admitted
            .map(|ticket| UpstreamPermit {
                admitted: Some((Arc::clone(inner), ticket)),
            })
            .map_err(|retry_after| UpstreamRejected { retry_after })
    }
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn settle(&self, ticket: Ticket, outcome: Outcome) {
        let transition = self.lock().settle(Instant::now(), ticket, outcome, self);
        self.observe(transition);
    }

    /// Logs and records a transition, after the state lock is released.
    fn observe(&self, transition: Option<Transition>) {
        let Some((from, to)) = transition else {
            return;
        };
        if to == CircuitState::Open {
            warn!(
                from = from.as_str(),
                "upstream circuit opened; rejecting inference requests"
            );
        } else {
            info!(from = from.as_str(), to = to.as_str(), "upstream circuit changed state");
        }
        self.metrics.record(from, to);
    }
}

impl State {
    /// The admitted request's ticket, or how long to wait.
    fn admit(&mut self, now: Instant, open_duration: Duration) -> (Result<Ticket, Duration>, Option<Transition>) {
        let generation = self.generation;
        match self.phase {
            Phase::Closed { .. } => (
                Ok(Ticket {
                    generation,
                    probe_deadline: None,
                }),
                None,
            ),
            Phase::Open { until } if now < until => (Err(until - now), None),
            Phase::Open { .. } => {
                let probe_deadline = now + open_duration;
                let transition = self.enter(Phase::HalfOpen {
                    probe_deadline: Some(probe_deadline),
                    probes: 1,
                });
                let ticket = Ticket {
                    generation: self.generation,
                    probe_deadline: Some(probe_deadline),
                };
                (Ok(ticket), Some(transition))
            }
            Phase::HalfOpen {
                probe_deadline: Some(deadline),
                ..
            } if now < deadline => (Err(deadline - now), None),
            Phase::HalfOpen { probes, .. } if probes >= MAX_RECOVERY_PROBES => (Err(open_duration), None),
            // No probe in flight, or the last one has run for the open duration:
            // admit another without dropping the earlier probe's outcome.
            Phase::HalfOpen { probes, .. } => {
                let probe_deadline = now + open_duration;
                self.phase = Phase::HalfOpen {
                    probe_deadline: Some(probe_deadline),
                    probes: probes + 1,
                };
                let ticket = Ticket {
                    generation,
                    probe_deadline: Some(probe_deadline),
                };
                (Ok(ticket), None)
            }
        }
    }

    fn settle(&mut self, now: Instant, ticket: Ticket, outcome: Outcome, inner: &Inner) -> Option<Transition> {
        if ticket.generation != self.generation {
            return None;
        }
        match (self.phase, outcome) {
            (Phase::Closed { failures, since }, Outcome::Failure) => {
                let (failures, since) = if failures == 0 || now.saturating_duration_since(since) >= inner.window {
                    (1, now)
                } else {
                    (failures + 1, since)
                };
                if failures >= inner.failure_threshold.get() {
                    return Some(self.open(now, inner.open_duration));
                }
                self.phase = Phase::Closed { failures, since };
                None
            }
            (Phase::Closed { .. }, Outcome::Success) => {
                self.phase = Phase::Closed {
                    failures: 0,
                    since: now,
                };
                None
            }
            (Phase::HalfOpen { .. }, Outcome::Success) => Some(self.enter(Phase::Closed {
                failures: 0,
                since: now,
            })),
            (Phase::HalfOpen { .. }, Outcome::Failure) => Some(self.open(now, inner.open_duration)),
            (Phase::HalfOpen { probe_deadline, probes }, Outcome::Neutral) => {
                // Only the current probe frees the slot; an earlier one no longer holds it.
                let probe_deadline = if probe_deadline == ticket.probe_deadline {
                    None
                } else {
                    probe_deadline
                };
                self.phase = Phase::HalfOpen {
                    probe_deadline,
                    probes: probes.saturating_sub(1),
                };
                None
            }
            (Phase::Closed { .. }, Outcome::Neutral) | (Phase::Open { .. }, _) => None,
        }
    }

    fn open(&mut self, now: Instant, open_duration: Duration) -> Transition {
        self.enter(Phase::Open {
            until: now + open_duration,
        })
    }

    fn enter(&mut self, phase: Phase) -> Transition {
        let from = self.phase.state();
        self.phase = phase;
        self.generation += 1;
        (from, phase.state())
    }
}

impl UpstreamPermit {
    /// Settle with the status the upstream answered.
    pub(crate) fn settle_status(self, status: StatusCode) {
        let outcome = self.admitted.as_ref().map_or(Outcome::Neutral, |(inner, _)| {
            if inner.failure_statuses.contains(status) {
                Outcome::Failure
            } else if status.is_success() || status.is_redirection() {
                Outcome::Success
            } else {
                Outcome::Neutral
            }
        });
        self.settle(outcome);
    }

    /// Settle with the error that ended the send: only connect errors and
    /// timeouts count against the upstream.
    pub(crate) fn settle_error(self, error: &reqwest::Error) {
        let outcome = if error.is_connect() || error.is_timeout() {
            Outcome::Failure
        } else {
            Outcome::Neutral
        };
        self.settle(outcome);
    }

    /// Settle a request whose headers did not arrive in time.
    pub(crate) fn settle_timeout(self) {
        self.settle(Outcome::Failure);
    }

    /// Settle with the result of an upload: a timeout while the upload was
    /// waiting on the client's body is the client stalling, not the upstream.
    pub(crate) fn settle_upload(self, sent: &Result<reqwest::Response, reqwest::Error>, awaiting_client: bool) {
        match sent {
            Err(error) if error.is_timeout() && awaiting_client => self.settle(Outcome::Neutral),
            _ => self.settle_sent(sent),
        }
    }

    /// Settle with the result of a send.
    pub(crate) fn settle_sent(self, sent: &Result<reqwest::Response, reqwest::Error>) {
        match sent {
            Ok(response) => self.settle_status(response.status()),
            Err(error) => self.settle_error(error),
        }
    }

    fn settle(mut self, outcome: Outcome) {
        if let Some((inner, ticket)) = self.admitted.take() {
            inner.settle(ticket, outcome);
        }
    }
}

impl Drop for UpstreamPermit {
    fn drop(&mut self) {
        if let Some((inner, ticket)) = self.admitted.take() {
            inner.settle(ticket, Outcome::Neutral);
        }
    }
}

/// `agentic.upstream.circuit.state` holds one for the current state;
/// `agentic.upstream.circuit.transitions` counts entries into each state.
struct BreakerMetrics {
    state: UpDownCounter<i64>,
    transitions: Counter<u64>,
}

impl BreakerMetrics {
    fn new(meter: &Meter) -> Self {
        let metrics = Self {
            state: meter
                .i64_up_down_counter("agentic.upstream.circuit.state")
                .with_unit("{circuit}")
                .with_description("Upstream circuit breakers in each state.")
                .build(),
            transitions: meter
                .u64_counter("agentic.upstream.circuit.transitions")
                .with_unit("{transition}")
                .with_description("Upstream circuit breaker transitions, by the state entered.")
                .build(),
        };
        metrics.state.add(1, &[state_attribute(CircuitState::Closed)]);
        metrics
    }

    fn record(&self, from: CircuitState, to: CircuitState) {
        self.state.add(-1, &[state_attribute(from)]);
        self.state.add(1, &[state_attribute(to)]);
        self.transitions.add(1, &[state_attribute(to)]);
    }
}

fn state_attribute(state: CircuitState) -> KeyValue {
    KeyValue::new(ATTR_CIRCUIT_STATE, state.as_str())
}

#[cfg(test)]
mod tests;
