//! Opt-in circuit breaking for the configured inference upstream.

use std::num::NonZeroU32;
use std::time::Duration;

use http::StatusCode;

use crate::error::Error;

pub const UPSTREAM_BREAKER_FAILURE_THRESHOLD_ENV: &str = "AGENTIC_UPSTREAM_BREAKER_FAILURE_THRESHOLD";
pub const UPSTREAM_BREAKER_WINDOW_SECONDS_ENV: &str = "AGENTIC_UPSTREAM_BREAKER_WINDOW_SECONDS";
pub const UPSTREAM_BREAKER_OPEN_SECONDS_ENV: &str = "AGENTIC_UPSTREAM_BREAKER_OPEN_SECONDS";
pub const UPSTREAM_BREAKER_FAILURE_STATUSES_ENV: &str = "AGENTIC_UPSTREAM_BREAKER_FAILURE_STATUSES";

pub const DEFAULT_UPSTREAM_BREAKER_WINDOW: Duration = Duration::from_secs(60);
pub const DEFAULT_UPSTREAM_BREAKER_OPEN: Duration = Duration::from_secs(30);
/// Longest window or open duration accepted: one day.
pub const MAX_UPSTREAM_BREAKER_DURATION: Duration = Duration::from_hours(24);

/// When the gateway stops sending requests to a failing upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpstreamBreakerConfig {
    /// Consecutive failures within `window` that open the circuit; `None`
    /// disables the breaker.
    pub failure_threshold: Option<NonZeroU32>,
    /// How long a run of consecutive failures may take to reach the threshold.
    pub window: Duration,
    /// How long an open circuit rejects requests before admitting a probe.
    pub open_duration: Duration,
    /// Upstream statuses that count as failures.
    pub failure_statuses: FailureStatuses,
}

impl Default for UpstreamBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: None,
            window: DEFAULT_UPSTREAM_BREAKER_WINDOW,
            open_duration: DEFAULT_UPSTREAM_BREAKER_OPEN,
            failure_statuses: FailureStatuses::default(),
        }
    }
}

impl UpstreamBreakerConfig {
    /// Validates that the window and open duration are between one second and one day.
    ///
    /// # Errors
    /// Returns [`Error::Config`] naming the setting that is out of range.
    pub fn validate(&self) -> Result<(), Error> {
        for (setting, env, value) in [
            (
                "upstream_breaker_window_seconds",
                UPSTREAM_BREAKER_WINDOW_SECONDS_ENV,
                self.window,
            ),
            (
                "upstream_breaker_open_seconds",
                UPSTREAM_BREAKER_OPEN_SECONDS_ENV,
                self.open_duration,
            ),
        ] {
            if value < Duration::from_secs(1) || value > MAX_UPSTREAM_BREAKER_DURATION {
                return Err(Error::Config(format!(
                    "{setting} ({env}) must be between 1 and {} seconds",
                    MAX_UPSTREAM_BREAKER_DURATION.as_secs()
                )));
            }
        }
        Ok(())
    }
}

/// A set of `429` and `5xx` statuses; by default `502`, `503`, and `504`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FailureStatuses {
    /// Bit `n` is status `500 + n`.
    server_errors: u128,
    too_many_requests: bool,
}

impl Default for FailureStatuses {
    fn default() -> Self {
        Self::new(&[502, 503, 504]).expect("default statuses are 5xx")
    }
}

impl FailureStatuses {
    /// # Errors
    /// Returns [`Error::Config`] for a status other than `429` or `500`-`599`.
    pub fn new(statuses: &[u16]) -> Result<Self, Error> {
        let mut set = Self {
            server_errors: 0,
            too_many_requests: false,
        };
        for &status in statuses {
            match status {
                429 => set.too_many_requests = true,
                500..=599 => set.server_errors |= 1 << (status - 500),
                _ => {
                    return Err(Error::Config(format!(
                        "upstream breaker failure status {status} must be 429 or 500-599"
                    )));
                }
            }
        }
        Ok(set)
    }

    /// Parses a comma-separated list such as `502,503,504`.
    ///
    /// # Errors
    /// Returns [`Error::Config`] for an entry that is not a `429` or `5xx` status.
    pub fn parse(list: &str) -> Result<Self, Error> {
        let statuses = list
            .split(',')
            .map(|entry| {
                entry.trim().parse::<u16>().map_err(|_| {
                    Error::Config(format!(
                        "upstream breaker failure status {entry:?} is not a status code"
                    ))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Self::new(&statuses)
    }

    #[must_use]
    pub fn contains(self, status: StatusCode) -> bool {
        match status.as_u16() {
            429 => self.too_many_requests,
            code @ 500..=599 => self.server_errors & (1 << (code - 500)) != 0,
            _ => false,
        }
    }

    /// The statuses in ascending order.
    #[must_use]
    pub fn to_vec(self) -> Vec<u16> {
        let server_errors = (500..=599).filter(|code| self.server_errors & (1 << (code - 500)) != 0);
        self.too_many_requests
            .then_some(429)
            .into_iter()
            .chain(server_errors)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_statuses_default_to_gateway_errors_and_accept_429_and_5xx_only() {
        let default = FailureStatuses::default();
        assert_eq!(default.to_vec(), [502, 503, 504]);
        for (status, counted) in [
            (500, false),
            (502, true),
            (503, true),
            (504, true),
            (429, false),
            (400, false),
        ] {
            assert_eq!(
                default.contains(StatusCode::from_u16(status).unwrap()),
                counted,
                "{status}"
            );
        }

        let parsed = FailureStatuses::parse(" 429, 500,599 ").unwrap();
        assert_eq!(parsed.to_vec(), [429, 500, 599]);
        assert!(parsed.contains(StatusCode::TOO_MANY_REQUESTS));
        assert!(!parsed.contains(StatusCode::BAD_GATEWAY));

        let mut config = UpstreamBreakerConfig::default();
        assert!(config.validate().is_ok());
        config.open_duration = MAX_UPSTREAM_BREAKER_DURATION + Duration::from_secs(1);
        let error = config.validate().unwrap_err();
        assert!(error.to_string().contains("upstream_breaker_open_seconds"), "{error}");
        config.open_duration = DEFAULT_UPSTREAM_BREAKER_OPEN;
        config.window = Duration::ZERO;
        let error = config.validate().unwrap_err();
        assert!(error.to_string().contains("upstream_breaker_window_seconds"), "{error}");

        for invalid in ["404", "600", "499", "abc", ""] {
            let error = FailureStatuses::parse(invalid).unwrap_err();
            assert!(
                error.to_string().contains("upstream breaker failure status"),
                "{invalid}: {error}"
            );
        }
    }
}
