//! Admission and run-time limits for background responses.

use std::num::{NonZeroU64, NonZeroUsize};
use std::time::Duration;

use tokio::sync::Semaphore;

use crate::error::Error;

pub const DEFAULT_BACKGROUND_MAX_CONCURRENT: NonZeroUsize = NonZeroUsize::new(16).expect("default is nonzero");
pub const DEFAULT_BACKGROUND_MAX_QUEUED: usize = 64;
pub const DEFAULT_BACKGROUND_TIMEOUT_SECONDS: NonZeroU64 = NonZeroU64::new(1800).expect("default is nonzero");
/// `OpenAI` keeps a `store: false` background response "for roughly 10 minutes".
pub const DEFAULT_BACKGROUND_STORE_FALSE_RETENTION_SECONDS: NonZeroU64 =
    NonZeroU64::new(600).expect("default is nonzero");
/// 100 years of 365 days. A stored deadline adds the retention to the current time in `i64` milliseconds, which an
/// unbounded retention would overflow.
pub const MAX_BACKGROUND_STORE_FALSE_RETENTION_SECONDS: u64 = 100 * 365 * 24 * 60 * 60;

pub const BACKGROUND_MAX_CONCURRENT_ENV: &str = "AGENTIC_BACKGROUND_MAX_CONCURRENT";
pub const BACKGROUND_MAX_QUEUED_ENV: &str = "AGENTIC_BACKGROUND_MAX_QUEUED";
pub const BACKGROUND_TIMEOUT_SECONDS_ENV: &str = "AGENTIC_BACKGROUND_TIMEOUT_SECONDS";
pub const BACKGROUND_STORE_FALSE_RETENTION_SECONDS_ENV: &str = "AGENTIC_BACKGROUND_STORE_FALSE_RETENTION_SECONDS";

/// Limits on the background jobs one gateway instance runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackgroundConfig {
    /// Jobs that run at once. Further admitted jobs wait as `queued`.
    pub max_concurrent: NonZeroUsize,
    /// Admitted jobs that may wait for a run slot. A request beyond both
    /// limits is rejected with `503` instead of waiting.
    pub max_queued: usize,
    /// Run time allowed per job, from `in_progress` to its terminal status.
    pub timeout: Duration,
    /// How long a `store: false` background response stays retrievable after its terminal status, before it is
    /// deleted.
    pub store_false_retention: Duration,
}

impl Default for BackgroundConfig {
    fn default() -> Self {
        Self {
            max_concurrent: DEFAULT_BACKGROUND_MAX_CONCURRENT,
            max_queued: DEFAULT_BACKGROUND_MAX_QUEUED,
            timeout: Duration::from_secs(DEFAULT_BACKGROUND_TIMEOUT_SECONDS.get()),
            store_false_retention: Duration::from_secs(DEFAULT_BACKGROUND_STORE_FALSE_RETENTION_SECONDS.get()),
        }
    }
}

impl BackgroundConfig {
    /// Jobs admitted at once: running plus queued.
    ///
    /// # Errors
    /// Returns [`Error::Config`] when the sum exceeds what one semaphore can hold.
    pub fn max_admitted(&self) -> Result<usize, Error> {
        self.max_concurrent
            .get()
            .checked_add(self.max_queued)
            .filter(|admitted| *admitted <= Semaphore::MAX_PERMITS)
            .ok_or_else(|| {
                Error::Config(format!(
                    "background_max_concurrent ({}) plus background_max_queued ({}) cannot exceed {}",
                    self.max_concurrent,
                    self.max_queued,
                    Semaphore::MAX_PERMITS
                ))
            })
    }

    /// The `store: false` retention in stored milliseconds.
    #[must_use]
    pub fn store_false_retention_ms(&self) -> i64 {
        i64::try_from(self.store_false_retention.as_millis()).unwrap_or(i64::MAX)
    }

    /// Validates the admission bound, a non-zero timeout, and the `store: false` retention's range.
    ///
    /// # Errors
    /// Returns [`Error::Config`] for an admission bound past [`Semaphore::MAX_PERMITS`], a zero timeout, or a
    /// retention that is zero or past [`MAX_BACKGROUND_STORE_FALSE_RETENTION_SECONDS`].
    pub fn validate(&self) -> Result<(), Error> {
        self.max_admitted()?;
        if self.timeout.is_zero() {
            return Err(Error::Config(
                "background_timeout_seconds must be at least 1".to_owned(),
            ));
        }
        let longest = Duration::from_secs(MAX_BACKGROUND_STORE_FALSE_RETENTION_SECONDS);
        if self.store_false_retention.is_zero() || self.store_false_retention > longest {
            return Err(Error::Config(format!(
                "background_store_false_retention_seconds must be between 1 and \
                 {MAX_BACKGROUND_STORE_FALSE_RETENTION_SECONDS}"
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::common::utcnow_millis;

    #[test]
    fn defaults_admit_running_plus_queued_jobs() {
        let config = BackgroundConfig::default();
        assert_eq!(config.max_concurrent.get(), 16);
        assert_eq!(config.max_queued, 64);
        assert_eq!(config.timeout.as_secs(), 1800);
        assert_eq!(config.store_false_retention.as_secs(), 600);
        assert_eq!(config.store_false_retention_ms(), 600_000);
        assert_eq!(config.max_admitted().unwrap(), 80);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn the_admission_bound_is_checked_at_the_semaphore_limit() {
        let one = NonZeroUsize::new(1).unwrap();
        let at_limit = BackgroundConfig {
            max_concurrent: one,
            max_queued: Semaphore::MAX_PERMITS - 1,
            ..BackgroundConfig::default()
        };
        assert_eq!(at_limit.max_admitted().unwrap(), Semaphore::MAX_PERMITS);
        let past_limit = BackgroundConfig {
            max_queued: Semaphore::MAX_PERMITS,
            ..at_limit
        };
        assert!(past_limit.validate().is_err());
        let overflow = BackgroundConfig {
            max_concurrent: NonZeroUsize::MAX,
            max_queued: 1,
            ..at_limit
        };
        assert!(overflow.validate().is_err());
        let no_queue = BackgroundConfig {
            max_queued: 0,
            ..at_limit
        };
        assert_eq!(no_queue.max_admitted().unwrap(), 1);
    }

    #[test]
    fn a_zero_timeout_is_rejected_and_one_second_is_accepted() {
        let zero = BackgroundConfig {
            timeout: Duration::ZERO,
            ..BackgroundConfig::default()
        };
        assert!(zero.validate().is_err());
        let one = BackgroundConfig {
            timeout: Duration::from_secs(1),
            ..BackgroundConfig::default()
        };
        assert!(one.validate().is_ok());
    }

    #[test]
    fn the_store_false_retention_is_bounded_so_that_its_deadline_is_storable() {
        let retained = |seconds| BackgroundConfig {
            store_false_retention: Duration::from_secs(seconds),
            ..BackgroundConfig::default()
        };
        let max = MAX_BACKGROUND_STORE_FALSE_RETENTION_SECONDS;
        for (seconds, accepted) in [(0, false), (1, true), (max, true), (max + 1, false), (u64::MAX, false)] {
            assert_eq!(retained(seconds).validate().is_ok(), accepted, "{seconds}");
        }
        assert_eq!(retained(1).store_false_retention_ms(), 1000);
        assert!(
            retained(max)
                .store_false_retention_ms()
                .checked_add(utcnow_millis())
                .is_some()
        );
    }
}
