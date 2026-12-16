//! Deployment configuration for the gateway-executed `computer` tool.

use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::time::Duration;

use agentic_core::config::ComputerConfig;
use agentic_core::error::Error;
use agentic_core::utils::parse_comma_list;
use url::Url;

use crate::startup::config_file::ComputerFileConfig;
use crate::startup::web_fetch_config::env_parsed;

/// The remote browser's CDP endpoint; setting it enables `"execution": "server"`.
const COMPUTER_CDP_URL_ENV: &str = "AGENTIC_COMPUTER_CDP_URL";
/// Bearer token for the CDP endpoint. Environment only, so the secret never sits in the file.
const COMPUTER_CDP_TOKEN_ENV: &str = "AGENTIC_COMPUTER_CDP_TOKEN";
const COMPUTER_START_URL_ENV: &str = "AGENTIC_COMPUTER_START_URL";
/// Comma-separated hosts the browser may load.
const COMPUTER_ALLOWED_DOMAINS_ENV: &str = "AGENTIC_COMPUTER_ALLOWED_DOMAINS";
/// Comma-separated hosts the browser must not load.
const COMPUTER_BLOCKED_DOMAINS_ENV: &str = "AGENTIC_COMPUTER_BLOCKED_DOMAINS";
const COMPUTER_DISPLAY_WIDTH_ENV: &str = "AGENTIC_COMPUTER_DISPLAY_WIDTH";
const COMPUTER_DISPLAY_HEIGHT_ENV: &str = "AGENTIC_COMPUTER_DISPLAY_HEIGHT";
const COMPUTER_MAX_SESSIONS_ENV: &str = "AGENTIC_COMPUTER_MAX_SESSIONS";
const COMPUTER_IDLE_TIMEOUT_SECS_ENV: &str = "AGENTIC_COMPUTER_IDLE_TIMEOUT_SECS";
const COMPUTER_MAX_SESSION_LIFETIME_SECS_ENV: &str = "AGENTIC_COMPUTER_MAX_SESSION_LIFETIME_SECS";

/// Resolves the `computer` settings as environment variable > configuration file > default, then validates them.
pub(crate) fn resolve_computer_config(
    file: &ComputerFileConfig,
    env: impl Fn(&str) -> Option<String>,
) -> Result<ComputerConfig, Error> {
    let defaults = ComputerConfig::default();
    let endpoint = parsed_url(env(COMPUTER_CDP_URL_ENV), COMPUTER_CDP_URL_ENV)?
        .or(parsed_url(file.cdp_url.clone(), "computer.cdp_url")?);
    let start_url = parsed_url(env(COMPUTER_START_URL_ENV), COMPUTER_START_URL_ENV)?
        .or(parsed_url(file.start_url.clone(), "computer.start_url")?);
    let allowed_domains = env(COMPUTER_ALLOWED_DOMAINS_ENV)
        .map_or_else(|| file.allowed_domains.clone(), |value| parse_comma_list(&value));
    let blocked_domains = env(COMPUTER_BLOCKED_DOMAINS_ENV)
        .map_or_else(|| file.blocked_domains.clone(), |value| parse_comma_list(&value));
    let width = env_parsed::<NonZeroU32>(&env, COMPUTER_DISPLAY_WIDTH_ENV)?
        .or(file.display_width)
        .unwrap_or(defaults.display_width);
    let height = env_parsed::<NonZeroU32>(&env, COMPUTER_DISPLAY_HEIGHT_ENV)?
        .or(file.display_height)
        .unwrap_or(defaults.display_height);
    let max_sessions = env_parsed::<NonZeroUsize>(&env, COMPUTER_MAX_SESSIONS_ENV)?
        .or(file.max_sessions)
        .unwrap_or(defaults.max_sessions);
    let idle_timeout = env_parsed::<NonZeroU64>(&env, COMPUTER_IDLE_TIMEOUT_SECS_ENV)?
        .or(file.idle_timeout_secs)
        .map_or(defaults.idle_timeout, |secs| Duration::from_secs(secs.get()));
    let max_session_lifetime = env_parsed::<NonZeroU64>(&env, COMPUTER_MAX_SESSION_LIFETIME_SECS_ENV)?
        .or(file.max_session_lifetime_secs)
        .map_or(defaults.max_session_lifetime, |secs| Duration::from_secs(secs.get()));
    let config = defaults
        .with_endpoint(endpoint)
        .with_auth_token(env(COMPUTER_CDP_TOKEN_ENV))
        .with_start_url(start_url)
        .with_allowed_domains(allowed_domains)
        .with_blocked_domains(blocked_domains)
        .with_display(width, height)
        .with_max_sessions(max_sessions)
        .with_idle_timeout(idle_timeout)
        .with_max_session_lifetime(max_session_lifetime);
    config.validate().map_err(|error| Error::Config(error.to_string()))?;
    Ok(config)
}

fn parsed_url(value: Option<String>, name: &str) -> Result<Option<Url>, Error> {
    value
        .map(|value| Url::parse(value.trim()).map_err(|error| Error::Config(format!("{name} must be a URL: {error}"))))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_from<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        }
    }

    #[test]
    fn computer_config_is_disabled_when_nothing_is_set() {
        let config = resolve_computer_config(&ComputerFileConfig::default(), env_from(&[])).expect("defaults");
        assert_eq!(config, ComputerConfig::default());
        assert!(!config.is_enabled());
    }

    #[test]
    fn computer_config_reads_the_file_and_lets_the_environment_win() {
        let file = ComputerFileConfig {
            cdp_url: Some("ws://file-browser:9222/devtools/browser/1".to_owned()),
            start_url: Some("https://example.com/".to_owned()),
            allowed_domains: vec!["example.com".to_owned()],
            blocked_domains: Vec::new(),
            display_width: NonZeroU32::new(800),
            display_height: NonZeroU32::new(600),
            max_sessions: NonZeroUsize::new(2),
            idle_timeout_secs: NonZeroU64::new(30),
            max_session_lifetime_secs: NonZeroU64::new(60),
        };
        let config = resolve_computer_config(&file, env_from(&[])).expect("file settings");
        assert!(config.is_enabled());
        assert_eq!(config.display_width.get(), 800);
        assert_eq!(config.max_sessions.get(), 2);
        assert_eq!(config.idle_timeout, Duration::from_secs(30));
        assert_eq!(config.auth_token, None);

        let config = resolve_computer_config(
            &file,
            env_from(&[
                ("AGENTIC_COMPUTER_CDP_URL", "ws://env-browser:9222/devtools/browser/2"),
                ("AGENTIC_COMPUTER_CDP_TOKEN", "secret"),
                ("AGENTIC_COMPUTER_ALLOWED_DOMAINS", "example.com, example.org"),
                ("AGENTIC_COMPUTER_MAX_SESSIONS", "4"),
            ]),
        )
        .expect("environment overrides");
        assert_eq!(config.endpoint.unwrap().host_str(), Some("env-browser"));
        assert_eq!(config.auth_token.as_deref(), Some("secret"));
        assert_eq!(config.allowed_domains, ["example.com", "example.org"]);
        assert_eq!(config.max_sessions.get(), 4);
    }

    #[test]
    fn computer_config_rejects_an_endpoint_without_an_allow_list_and_bad_values() {
        let error = resolve_computer_config(
            &ComputerFileConfig::default(),
            env_from(&[("AGENTIC_COMPUTER_CDP_URL", "ws://browser:9222/")]),
        )
        .expect_err("empty allow-list");
        assert!(
            error.to_string().contains("allowed_domains must not be empty"),
            "{error}"
        );
        for (name, value, expected) in [
            (
                "AGENTIC_COMPUTER_CDP_URL",
                "not a url",
                "AGENTIC_COMPUTER_CDP_URL must be a URL",
            ),
            (
                "AGENTIC_COMPUTER_MAX_SESSIONS",
                "0",
                "AGENTIC_COMPUTER_MAX_SESSIONS must be",
            ),
        ] {
            let error =
                resolve_computer_config(&ComputerFileConfig::default(), env_from(&[(name, value)])).expect_err(name);
            assert!(error.to_string().contains(expected), "{error}");
        }
    }
}
