//! Gateway admission settings from the `[server]` table.
//!
//! Each setting resolves as CLI argument > environment variable >
//! configuration file > default. An explicit CLI argument short-circuits the
//! lower-priority sources, so a stale or malformed value inherited from the
//! environment cannot block startup when the operator names a valid value.

use std::env::VarError;
use std::num::{NonZeroU32, NonZeroUsize};

use crate::app::DEFAULT_MAX_REQUEST_BODY_SIZE;
use crate::rate_limit::{RateLimitBackend, RateLimitConfig, RateLimitFailureMode};
use agentic_core::error::Error;
use clap::{Args, ValueEnum};

use crate::startup::config_file::ServerFileConfig;

/// Environment override for the serialized request-size ceiling.
pub(crate) const MAX_REQUEST_BODY_SIZE_ENV: &str = "AGENTIC_MAX_REQUEST_BODY_SIZE_BYTES";
/// Environment override for each caller's request rate.
pub(crate) const RATE_LIMIT_REQUESTS_PER_MINUTE_ENV: &str = "AGENTIC_RATE_LIMIT_REQUESTS_PER_MINUTE";
/// Environment override for each caller's burst.
pub(crate) const RATE_LIMIT_BURST_ENV: &str = "AGENTIC_RATE_LIMIT_BURST";
/// Environment override for where the buckets live.
pub(crate) const RATE_LIMIT_BACKEND_ENV: &str = "AGENTIC_RATE_LIMIT_BACKEND";
/// Environment override for the database backend's failure mode.
pub(crate) const RATE_LIMIT_FAILURE_MODE_ENV: &str = "AGENTIC_RATE_LIMIT_FAILURE_MODE";

#[derive(Args, Clone, Debug, Default)]
pub(crate) struct RateLimitArgs {
    /// Requests each caller may send per minute; unset disables rate limiting.
    /// Overrides `AGENTIC_RATE_LIMIT_REQUESTS_PER_MINUTE` and
    /// `server.rate_limit_requests_per_minute` in the configuration file.
    #[arg(long, global = true)]
    pub rate_limit_requests_per_minute: Option<NonZeroU32>,

    /// Requests a caller may send at once before the per-minute rate applies;
    /// defaults to the per-minute rate. Overrides `AGENTIC_RATE_LIMIT_BURST` and
    /// `server.rate_limit_burst` in the configuration file.
    #[arg(long, global = true)]
    pub rate_limit_burst: Option<NonZeroU32>,

    /// Where the buckets live: `memory` limits each gateway process on its own;
    /// `database` shares one limit per caller across every gateway on the
    /// persistence database. Defaults to `memory`. Overrides
    /// `AGENTIC_RATE_LIMIT_BACKEND` and `server.rate_limit_backend` in the
    /// configuration file.
    #[arg(id = "rate_limit_backend", long = "rate-limit-backend", global = true, value_enum)]
    pub backend: Option<RateLimitBackend>,

    /// What the `database` backend does with a request when the database fails
    /// or does not answer within a second: `fail_open` admits it, and limits
    /// this process on its own while a hung database is not being asked;
    /// `fail_closed` rejects it. Defaults to `fail_open`. Overrides
    /// `AGENTIC_RATE_LIMIT_FAILURE_MODE` and `server.rate_limit_failure_mode` in
    /// the configuration file.
    #[arg(
        id = "rate_limit_failure_mode",
        long = "rate-limit-failure-mode",
        global = true,
        value_enum
    )]
    pub failure_mode: Option<RateLimitFailureMode>,
}

pub(crate) fn resolve_max_request_body_size(
    cli: Option<NonZeroUsize>,
    file: Option<NonZeroUsize>,
) -> Result<NonZeroUsize, Error> {
    resolve_max_request_body_size_value(cli, file, std::env::var(MAX_REQUEST_BODY_SIZE_ENV))
}

pub(crate) fn resolve_max_request_body_size_value(
    cli: Option<NonZeroUsize>,
    file: Option<NonZeroUsize>,
    value: Result<String, VarError>,
) -> Result<NonZeroUsize, Error> {
    if let Some(cli) = cli {
        return Ok(cli);
    }
    crate::startup::parse_env_nonzero_usize_value(
        MAX_REQUEST_BODY_SIZE_ENV,
        value,
        file.unwrap_or(DEFAULT_MAX_REQUEST_BODY_SIZE),
    )
}

/// The per-caller rate limit, or `None` when no rate is configured.
pub(crate) fn resolve_rate_limit(
    cli: &RateLimitArgs,
    file: &ServerFileConfig,
) -> Result<Option<RateLimitConfig>, Error> {
    let rate = resolve_rate_limit_values(
        cli,
        file,
        std::env::var(RATE_LIMIT_REQUESTS_PER_MINUTE_ENV),
        std::env::var(RATE_LIMIT_BURST_ENV),
    )?;
    resolve_rate_limit_backend_values(
        rate,
        cli,
        file,
        std::env::var(RATE_LIMIT_BACKEND_ENV),
        std::env::var(RATE_LIMIT_FAILURE_MODE_ENV),
    )
}

/// `rate` with its configured backend.
pub(crate) fn resolve_rate_limit_backend_values(
    rate: Option<RateLimitConfig>,
    cli: &RateLimitArgs,
    file: &ServerFileConfig,
    backend: Result<String, VarError>,
    failure_mode: Result<String, VarError>,
) -> Result<Option<RateLimitConfig>, Error> {
    let backend = resolve_choice(RATE_LIMIT_BACKEND_ENV, cli.backend, backend, file.rate_limit_backend)?;
    let failure_mode = resolve_choice(
        RATE_LIMIT_FAILURE_MODE_ENV,
        cli.failure_mode,
        failure_mode,
        file.rate_limit_failure_mode,
    )?;
    let Some(rate) = rate else {
        return match (backend, failure_mode) {
            (None, None) => Ok(None),
            (Some(_), _) => Err(Error::Config(format!(
                "{RATE_LIMIT_BACKEND_ENV} requires {RATE_LIMIT_REQUESTS_PER_MINUTE_ENV}"
            ))),
            (None, Some(_)) => Err(Error::Config(format!(
                "{RATE_LIMIT_FAILURE_MODE_ENV} requires {RATE_LIMIT_REQUESTS_PER_MINUTE_ENV}"
            ))),
        };
    };
    // The failure mode applies only to the database backend, so choosing `memory`
    // over a file's `database` settings rolls back without editing the file.
    Ok(Some(match backend {
        Some(RateLimitBackend::Database) => rate.with_database(failure_mode.unwrap_or_default()),
        Some(RateLimitBackend::Memory) | None => rate,
    }))
}

pub(crate) fn resolve_rate_limit_values(
    cli: &RateLimitArgs,
    file: &ServerFileConfig,
    requests_per_minute: Result<String, VarError>,
    burst: Result<String, VarError>,
) -> Result<Option<RateLimitConfig>, Error> {
    let requests_per_minute = resolve_nonzero_u32(
        RATE_LIMIT_REQUESTS_PER_MINUTE_ENV,
        cli.rate_limit_requests_per_minute,
        requests_per_minute,
        file.rate_limit_requests_per_minute,
    )?;
    let burst = resolve_nonzero_u32(RATE_LIMIT_BURST_ENV, cli.rate_limit_burst, burst, file.rate_limit_burst)?;
    match (requests_per_minute, burst) {
        (None, None) => Ok(None),
        (None, Some(_)) => Err(Error::Config(format!(
            "{RATE_LIMIT_BURST_ENV} requires {RATE_LIMIT_REQUESTS_PER_MINUTE_ENV}"
        ))),
        (Some(requests_per_minute), burst) => RateLimitConfig::new(requests_per_minute, burst)
            .map(Some)
            .map_err(|error| Error::Config(format!("invalid {RATE_LIMIT_BURST_ENV}: {error}"))),
    }
}

fn resolve_nonzero_u32(
    name: &str,
    cli: Option<NonZeroU32>,
    value: Result<String, VarError>,
    file: Option<NonZeroU32>,
) -> Result<Option<NonZeroU32>, Error> {
    if cli.is_some() {
        return Ok(cli);
    }
    match value {
        Ok(value) => value
            .parse::<NonZeroU32>()
            .map(Some)
            .map_err(|error| Error::Config(format!("{name} must be a positive integer: {error}"))),
        Err(VarError::NotPresent) => Ok(file),
        Err(error) => Err(Error::Config(format!("failed to read {name}: {error}"))),
    }
}

fn resolve_choice<T: ValueEnum>(
    name: &str,
    cli: Option<T>,
    value: Result<String, VarError>,
    file: Option<T>,
) -> Result<Option<T>, Error> {
    if cli.is_some() {
        return Ok(cli);
    }
    match value {
        Ok(value) => T::from_str(value.trim(), true).map(Some).map_err(|_| {
            let expected = T::value_variants()
                .iter()
                .filter_map(ValueEnum::to_possible_value)
                .map(|choice| choice.get_name().to_owned())
                .collect::<Vec<_>>()
                .join(", ");
            Error::Config(format!("{name} must be one of {expected}, not {value:?}"))
        }),
        Err(VarError::NotPresent) => Ok(file),
        Err(error) => Err(Error::Config(format!("failed to read {name}: {error}"))),
    }
}

/// The `[server]` table a generated configuration file records from the environment.
pub(crate) fn generated_server_file_config(environment: impl Fn(&str) -> Option<String>) -> ServerFileConfig {
    ServerFileConfig {
        max_request_body_size_bytes: environment(MAX_REQUEST_BODY_SIZE_ENV).and_then(|value| value.parse().ok()),
        rate_limit_requests_per_minute: environment(RATE_LIMIT_REQUESTS_PER_MINUTE_ENV)
            .and_then(|value| value.parse().ok()),
        rate_limit_burst: environment(RATE_LIMIT_BURST_ENV).and_then(|value| value.parse().ok()),
        rate_limit_backend: environment(RATE_LIMIT_BACKEND_ENV)
            .and_then(|value| RateLimitBackend::from_str(value.trim(), true).ok()),
        rate_limit_failure_mode: environment(RATE_LIMIT_FAILURE_MODE_ENV)
            .and_then(|value| RateLimitFailureMode::from_str(value.trim(), true).ok()),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    const MISSING: Result<String, VarError> = Err(VarError::NotPresent);

    fn rate(value: u32) -> Option<NonZeroU32> {
        NonZeroU32::new(value)
    }

    fn file(requests_per_minute: Option<NonZeroU32>, burst: Option<NonZeroU32>) -> ServerFileConfig {
        ServerFileConfig {
            rate_limit_requests_per_minute: requests_per_minute,
            rate_limit_burst: burst,
            ..ServerFileConfig::default()
        }
    }

    fn resolved(
        cli: &RateLimitArgs,
        file: &ServerFileConfig,
        requests_per_minute: Result<String, VarError>,
        burst: Result<String, VarError>,
    ) -> Option<(u32, u32)> {
        resolve_rate_limit_values(cli, file, requests_per_minute, burst)
            .unwrap()
            .map(|config| (config.requests_per_minute().get(), config.burst().get()))
    }

    #[test]
    fn rate_limiting_is_off_unless_a_rate_is_configured() {
        assert_eq!(
            resolved(
                &RateLimitArgs::default(),
                &ServerFileConfig::default(),
                MISSING,
                MISSING
            ),
            None
        );
    }

    #[test]
    fn each_rate_limit_knob_resolves_cli_then_environment_then_file() {
        let none = RateLimitArgs::default();
        let file = file(rate(60), rate(5));
        assert_eq!(resolved(&none, &file, MISSING, MISSING), Some((60, 5)), "file");
        assert_eq!(
            resolved(&none, &file, Ok("120".to_owned()), Ok("7".to_owned())),
            Some((120, 7)),
            "the environment overrides the file"
        );
        let cli = RateLimitArgs {
            rate_limit_requests_per_minute: rate(240),
            rate_limit_burst: rate(9),
            ..RateLimitArgs::default()
        };
        assert_eq!(
            resolved(&cli, &file, Ok("0".to_owned()), Ok("x".to_owned())),
            Some((240, 9)),
            "the CLI overrides a malformed environment value"
        );
    }

    #[test]
    fn the_burst_defaults_to_the_rate() {
        let file = file(rate(30), None);
        assert_eq!(
            resolved(&RateLimitArgs::default(), &file, MISSING, MISSING),
            Some((30, 30))
        );
    }

    #[test]
    fn invalid_rate_limit_settings_name_the_knob() {
        let none = RateLimitArgs::default();
        let empty = ServerFileConfig::default();
        for (requests_per_minute, burst, knob) in [
            (Ok("0".to_owned()), MISSING, RATE_LIMIT_REQUESTS_PER_MINUTE_ENV),
            (Ok("fast".to_owned()), MISSING, RATE_LIMIT_REQUESTS_PER_MINUTE_ENV),
            (Ok("60".to_owned()), Ok("0".to_owned()), RATE_LIMIT_BURST_ENV),
            (MISSING, Ok("5".to_owned()), RATE_LIMIT_BURST_ENV),
            (Ok("1".to_owned()), Ok("61".to_owned()), RATE_LIMIT_BURST_ENV),
        ] {
            let error = resolve_rate_limit_values(&none, &empty, requests_per_minute, burst).unwrap_err();
            assert!(error.to_string().contains(knob), "{error}");
        }
    }

    #[test]
    fn rate_limit_flags_parse_as_positive_integers() {
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            rate_limit: RateLimitArgs,
        }
        let cli = Cli::try_parse_from([
            "agentic-server",
            "--rate-limit-requests-per-minute",
            "90",
            "--rate-limit-burst",
            "3",
        ])
        .unwrap();
        assert_eq!(cli.rate_limit.rate_limit_requests_per_minute, rate(90));
        assert_eq!(cli.rate_limit.rate_limit_burst, rate(3));
        assert!(Cli::try_parse_from(["agentic-server", "--rate-limit-requests-per-minute", "0"]).is_err());
    }

    fn backend(
        rate: Option<RateLimitConfig>,
        cli: &RateLimitArgs,
        file: &ServerFileConfig,
        backend: Result<String, VarError>,
        failure_mode: Result<String, VarError>,
    ) -> Result<Option<(RateLimitBackend, Option<RateLimitFailureMode>)>, Error> {
        resolve_rate_limit_backend_values(rate, cli, file, backend, failure_mode)
            .map(|config| config.map(|config| (config.backend(), config.failure_mode())))
    }

    #[test]
    fn the_backend_defaults_to_memory_and_the_database_fails_open() {
        let rate = RateLimitConfig::new(NonZeroU32::MIN, None).ok();
        let none = RateLimitArgs::default();
        let empty = ServerFileConfig::default();
        assert_eq!(
            backend(rate, &none, &empty, MISSING, MISSING).unwrap(),
            Some((RateLimitBackend::Memory, None))
        );
        assert_eq!(
            backend(rate, &none, &empty, Ok("Database".to_owned()), MISSING).unwrap(),
            Some((RateLimitBackend::Database, Some(RateLimitFailureMode::FailOpen))),
            "environment values are case-insensitive"
        );
        assert_eq!(
            backend(rate, &none, &empty, MISSING, Ok("fail_closed".to_owned())).unwrap(),
            Some((RateLimitBackend::Memory, None)),
            "the memory backend ignores the failure mode"
        );
        assert_eq!(backend(None, &none, &empty, MISSING, MISSING).unwrap(), None);
    }

    #[test]
    fn each_backend_knob_resolves_cli_then_environment_then_file() {
        let rate = RateLimitConfig::new(NonZeroU32::MIN, None).ok();
        let none = RateLimitArgs::default();
        let file = ServerFileConfig {
            rate_limit_backend: Some(RateLimitBackend::Database),
            rate_limit_failure_mode: Some(RateLimitFailureMode::FailClosed),
            ..ServerFileConfig::default()
        };
        let database = |failure_mode| Some((RateLimitBackend::Database, Some(failure_mode)));
        assert_eq!(
            backend(rate, &none, &file, MISSING, MISSING).unwrap(),
            database(RateLimitFailureMode::FailClosed),
            "file"
        );
        assert_eq!(
            backend(rate, &none, &file, MISSING, Ok("fail_open".to_owned())).unwrap(),
            database(RateLimitFailureMode::FailOpen),
            "the environment overrides the file"
        );
        assert_eq!(
            backend(rate, &none, &file, Ok("memory".to_owned()), MISSING).unwrap(),
            Some((RateLimitBackend::Memory, None)),
            "choosing memory over the file's database settings drops their failure mode"
        );
        let cli = RateLimitArgs {
            backend: Some(RateLimitBackend::Memory),
            ..RateLimitArgs::default()
        };
        assert_eq!(
            backend(
                rate,
                &cli,
                &ServerFileConfig::default(),
                Ok("redis".to_owned()),
                MISSING
            )
            .unwrap(),
            Some((RateLimitBackend::Memory, None)),
            "the CLI overrides a malformed environment value"
        );
    }

    #[test]
    fn invalid_backend_settings_name_the_knob() {
        let rate = RateLimitConfig::new(NonZeroU32::MIN, None).ok();
        let none = RateLimitArgs::default();
        let empty = ServerFileConfig::default();
        for (rate, backend_value, failure_mode, knob) in [
            (rate, Ok("redis".to_owned()), MISSING, RATE_LIMIT_BACKEND_ENV),
            (rate, MISSING, Ok("fail-open".to_owned()), RATE_LIMIT_FAILURE_MODE_ENV),
            (
                None,
                Ok("database".to_owned()),
                MISSING,
                RATE_LIMIT_REQUESTS_PER_MINUTE_ENV,
            ),
            (
                None,
                MISSING,
                Ok("fail_open".to_owned()),
                RATE_LIMIT_REQUESTS_PER_MINUTE_ENV,
            ),
        ] {
            let error = backend(rate, &none, &empty, backend_value, failure_mode).unwrap_err();
            assert!(error.to_string().contains(knob), "{error}");
        }
    }

    #[test]
    fn backend_flags_parse_in_snake_case() {
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            rate_limit: RateLimitArgs,
        }
        let cli = Cli::try_parse_from([
            "agentic-server",
            "--rate-limit-backend",
            "database",
            "--rate-limit-failure-mode",
            "fail_closed",
        ])
        .unwrap();
        assert_eq!(cli.rate_limit.backend, Some(RateLimitBackend::Database));
        assert_eq!(cli.rate_limit.failure_mode, Some(RateLimitFailureMode::FailClosed));
        assert!(Cli::try_parse_from(["agentic-server", "--rate-limit-backend", "redis"]).is_err());
    }

    #[test]
    fn a_generated_configuration_records_the_environment() {
        let environment = |name: &str| match name {
            RATE_LIMIT_REQUESTS_PER_MINUTE_ENV => Some("60".to_owned()),
            RATE_LIMIT_BURST_ENV => Some("4".to_owned()),
            RATE_LIMIT_BACKEND_ENV => Some("database".to_owned()),
            RATE_LIMIT_FAILURE_MODE_ENV => Some("fail_closed".to_owned()),
            MAX_REQUEST_BODY_SIZE_ENV => Some("2048".to_owned()),
            _ => None,
        };
        let server = generated_server_file_config(environment);
        assert_eq!(server.rate_limit_requests_per_minute, rate(60));
        assert_eq!(server.rate_limit_burst, rate(4));
        assert_eq!(server.rate_limit_backend, Some(RateLimitBackend::Database));
        assert_eq!(server.rate_limit_failure_mode, Some(RateLimitFailureMode::FailClosed));
        assert_eq!(server.max_request_body_size_bytes, NonZeroUsize::new(2048));
    }
}
