//! Operator configuration for the gateway-executed `computer` tool.
//!
//! The gateway runs a request's computer actions itself only when the request declares
//! `{"type": "computer", "execution": "server"}` and the operator configured a browser here. The browser is
//! remote: the gateway drives it over the Chrome debugging protocol (CDP) at [`ComputerConfig::endpoint`] and never
//! launches one.

use std::fmt;
use std::num::{NonZeroU32, NonZeroUsize};
use std::time::Duration;

use thiserror::Error;
use url::{Host, Url};

use crate::tool::domain_policy::{DomainFilter, validate_domain_entry};

/// Default screenshot width and height, in CSS pixels.
pub const DEFAULT_COMPUTER_DISPLAY_WIDTH: NonZeroU32 = NonZeroU32::new(1024).expect("default is nonzero");
pub const DEFAULT_COMPUTER_DISPLAY_HEIGHT: NonZeroU32 = NonZeroU32::new(768).expect("default is nonzero");
/// Largest screenshot width or height: a larger screen's capture would not fit the browser's message size.
pub const MAX_COMPUTER_DISPLAY_SIZE: u32 = 4096;
/// Browser sessions open at once across every response.
pub const DEFAULT_COMPUTER_MAX_SESSIONS: NonZeroUsize = NonZeroUsize::new(16).expect("default is nonzero");
/// An unused session is closed after this long.
pub const DEFAULT_COMPUTER_IDLE_TIMEOUT: Duration = Duration::from_mins(5);
/// A session is closed this long after it opened, however often it is used.
pub const DEFAULT_COMPUTER_MAX_SESSION_LIFETIME: Duration = Duration::from_mins(30);

/// Settings of the gateway-executed `computer` tool.
///
/// Disabled unless [`Self::endpoint`] is set. Construct with [`ComputerConfig::default`] and the `with_*`
/// builders; the struct is non-exhaustive so adding a setting is not a breaking change for downstream crates.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ComputerConfig {
    /// The remote browser's CDP endpoint: a `ws://` or `wss://` URL used as given, or an `http://` or
    /// `https://` URL whose `/json/version` names the WebSocket URL, which must keep the endpoint's host and port.
    /// `None` disables server execution.
    pub endpoint: Option<Url>,
    /// Sent as `Authorization: Bearer <token>` when connecting, so the secret never appears in a URL.
    pub auth_token: Option<String>,
    /// The page a new session opens. Its host must pass the domain lists.
    pub start_url: Option<Url>,
    /// Hosts the browser may load pages and subresources from. Must not be empty when the tool is enabled.
    pub allowed_domains: Vec<String>,
    /// Hosts refused even when an allowed domain matches them.
    pub blocked_domains: Vec<String>,
    /// Viewport width, which is also the screenshot width.
    pub display_width: NonZeroU32,
    /// Viewport height, which is also the screenshot height.
    pub display_height: NonZeroU32,
    /// Browser sessions open at once across every response.
    pub max_sessions: NonZeroUsize,
    /// An unused session is closed after this long.
    pub idle_timeout: Duration,
    /// A session is closed this long after it opened.
    pub max_session_lifetime: Duration,
}

impl Default for ComputerConfig {
    fn default() -> Self {
        Self {
            endpoint: None,
            auth_token: None,
            start_url: None,
            allowed_domains: Vec::new(),
            blocked_domains: Vec::new(),
            display_width: DEFAULT_COMPUTER_DISPLAY_WIDTH,
            display_height: DEFAULT_COMPUTER_DISPLAY_HEIGHT,
            max_sessions: DEFAULT_COMPUTER_MAX_SESSIONS,
            idle_timeout: DEFAULT_COMPUTER_IDLE_TIMEOUT,
            max_session_lifetime: DEFAULT_COMPUTER_MAX_SESSION_LIFETIME,
        }
    }
}

impl fmt::Debug for ComputerConfig {
    /// Redacts `auth_token` so debug-printing any enclosing config never logs the secret.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ComputerConfig")
            .field("endpoint", &self.endpoint.as_ref().map(redacted_endpoint))
            .field("auth_token", &self.auth_token.as_ref().map(|_| "<redacted>"))
            .field("start_url", &self.start_url.as_ref().map(redacted_endpoint))
            .field("allowed_domains", &self.allowed_domains)
            .field("blocked_domains", &self.blocked_domains)
            .field("display_width", &self.display_width)
            .field("display_height", &self.display_height)
            .field("max_sessions", &self.max_sessions)
            .field("idle_timeout", &self.idle_timeout)
            .field("max_session_lifetime", &self.max_session_lifetime)
            .finish()
    }
}

/// A URL without credentials, path or query, any of which may carry a token.
fn redacted_endpoint(endpoint: &Url) -> String {
    format!(
        "{}://{}{}",
        endpoint.scheme(),
        endpoint.host_str().unwrap_or_default(),
        endpoint.port().map(|port| format!(":{port}")).unwrap_or_default()
    )
}

/// A computer configuration that cannot be used.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ComputerConfigError {
    #[error("computer endpoint must use ws, wss, http or https, not {0:?}")]
    EndpointScheme(String),
    #[error("computer allowed_domains must not be empty when an endpoint is configured")]
    EmptyAllowList,
    #[error("computer {field} entry {entry:?} {reason}")]
    DomainEntry {
        field: &'static str,
        entry: String,
        reason: &'static str,
    },
    #[error("computer start_url must use http or https")]
    StartUrlScheme,
    #[error("computer start_url host is not admitted by the domain lists")]
    StartUrlBlocked,
    #[error("computer idle_timeout and max_session_lifetime must be greater than zero")]
    ZeroDuration,
    #[error("computer display_width and display_height must be at most {MAX_COMPUTER_DISPLAY_SIZE}")]
    DisplayTooLarge,
}

impl ComputerConfig {
    /// Whether the operator configured a browser, which is what lets a request run computer actions on the gateway.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.endpoint.is_some()
    }

    /// Whether the token would cross the network unencrypted: a `ws` or `http` endpoint on a host other than this
    /// machine's loopback interface.
    #[must_use]
    pub fn sends_token_in_plaintext(&self) -> bool {
        let Some(endpoint) = self.endpoint.as_ref().filter(|_| self.auth_token.is_some()) else {
            return false;
        };
        let loopback = match endpoint.host() {
            Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
            Some(Host::Ipv4(address)) => address.is_loopback(),
            Some(Host::Ipv6(address)) => address.is_loopback(),
            None => false,
        };
        matches!(endpoint.scheme(), "ws" | "http") && !loopback
    }

    /// Checks the settings before any session can open. A disabled configuration is always valid.
    ///
    /// # Errors
    ///
    /// [`ComputerConfigError`] naming the first unusable setting.
    pub fn validate(&self) -> Result<(), ComputerConfigError> {
        let Some(endpoint) = &self.endpoint else {
            return Ok(());
        };
        if !matches!(endpoint.scheme(), "ws" | "wss" | "http" | "https") {
            return Err(ComputerConfigError::EndpointScheme(endpoint.scheme().to_owned()));
        }
        if self.allowed_domains.iter().all(|entry| entry.trim().is_empty()) {
            return Err(ComputerConfigError::EmptyAllowList);
        }
        for (field, entries) in [
            ("allowed_domains", &self.allowed_domains),
            ("blocked_domains", &self.blocked_domains),
        ] {
            for entry in entries {
                validate_domain_entry(entry).map_err(|reason| ComputerConfigError::DomainEntry {
                    field,
                    entry: entry.clone(),
                    reason,
                })?;
            }
        }
        if self.idle_timeout.is_zero() || self.max_session_lifetime.is_zero() {
            return Err(ComputerConfigError::ZeroDuration);
        }
        if self.display_width.get() > MAX_COMPUTER_DISPLAY_SIZE || self.display_height.get() > MAX_COMPUTER_DISPLAY_SIZE
        {
            return Err(ComputerConfigError::DisplayTooLarge);
        }
        if let Some(start_url) = &self.start_url {
            if !matches!(start_url.scheme(), "http" | "https") {
                return Err(ComputerConfigError::StartUrlScheme);
            }
            let filter = DomainFilter::new(Some(&self.allowed_domains), Some(&self.blocked_domains));
            if !filter.allows(start_url.as_str()) {
                return Err(ComputerConfigError::StartUrlBlocked);
            }
        }
        Ok(())
    }

    /// Sets the CDP endpoint; `None` disables server execution.
    #[must_use]
    pub fn with_endpoint(mut self, endpoint: Option<Url>) -> Self {
        self.endpoint = endpoint;
        self
    }

    /// Sets the bearer token sent when connecting.
    #[must_use]
    pub fn with_auth_token(mut self, auth_token: Option<String>) -> Self {
        self.auth_token = auth_token;
        self
    }

    /// Sets the page a new session opens.
    #[must_use]
    pub fn with_start_url(mut self, start_url: Option<Url>) -> Self {
        self.start_url = start_url;
        self
    }

    /// Sets the hosts the browser may load.
    #[must_use]
    pub fn with_allowed_domains(mut self, allowed_domains: Vec<String>) -> Self {
        self.allowed_domains = allowed_domains;
        self
    }

    /// Sets the hosts the browser must not load.
    #[must_use]
    pub fn with_blocked_domains(mut self, blocked_domains: Vec<String>) -> Self {
        self.blocked_domains = blocked_domains;
        self
    }

    /// Sets the viewport, which is the screenshot size.
    #[must_use]
    pub const fn with_display(mut self, width: NonZeroU32, height: NonZeroU32) -> Self {
        self.display_width = width;
        self.display_height = height;
        self
    }

    /// Sets how many sessions may be open at once.
    #[must_use]
    pub const fn with_max_sessions(mut self, max_sessions: NonZeroUsize) -> Self {
        self.max_sessions = max_sessions;
        self
    }

    /// Sets how long an unused session stays open.
    #[must_use]
    pub const fn with_idle_timeout(mut self, idle_timeout: Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self
    }

    /// Sets how long a session may stay open in total.
    #[must_use]
    pub const fn with_max_session_lifetime(mut self, max_session_lifetime: Duration) -> Self {
        self.max_session_lifetime = max_session_lifetime;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled() -> ComputerConfig {
        ComputerConfig::default()
            .with_endpoint(Some(Url::parse("ws://browser:9222/devtools/browser/abc").unwrap()))
            .with_allowed_domains(vec!["example.com".to_owned()])
    }

    #[test]
    fn a_disabled_configuration_is_valid_and_disabled() {
        let config = ComputerConfig::default();
        assert!(!config.is_enabled());
        assert_eq!(config.validate(), Ok(()));
    }

    #[test]
    fn an_endpoint_needs_a_non_empty_allow_list() {
        let config = enabled().with_allowed_domains(Vec::new());
        assert_eq!(config.validate(), Err(ComputerConfigError::EmptyAllowList));
        assert_eq!(enabled().validate(), Ok(()));
    }

    #[test]
    fn rejects_unusable_endpoints_entries_and_start_pages() {
        let config = enabled().with_endpoint(Some(Url::parse("file:///tmp/socket").unwrap()));
        assert!(matches!(config.validate(), Err(ComputerConfigError::EndpointScheme(_))));
        let config = enabled().with_blocked_domains(vec!["https://evil.test/".to_owned()]);
        assert!(matches!(
            config.validate(),
            Err(ComputerConfigError::DomainEntry { .. })
        ));
        let config = enabled().with_start_url(Some(Url::parse("https://other.test/").unwrap()));
        assert_eq!(config.validate(), Err(ComputerConfigError::StartUrlBlocked));
        let config = enabled().with_start_url(Some(Url::parse("file:///etc/passwd").unwrap()));
        assert_eq!(config.validate(), Err(ComputerConfigError::StartUrlScheme));
        let config = enabled().with_start_url(Some(Url::parse("https://www.example.com/").unwrap()));
        assert_eq!(config.validate(), Ok(()));
    }

    #[test]
    fn rejects_a_display_larger_than_a_capture_can_carry() {
        let size = |value: u32| NonZeroU32::new(value).unwrap();
        let config = enabled().with_display(size(MAX_COMPUTER_DISPLAY_SIZE + 1), size(768));
        assert_eq!(config.validate(), Err(ComputerConfigError::DisplayTooLarge));
        let config = enabled().with_display(size(MAX_COMPUTER_DISPLAY_SIZE), size(MAX_COMPUTER_DISPLAY_SIZE));
        assert_eq!(config.validate(), Ok(()));
    }

    #[test]
    fn a_token_over_an_unencrypted_endpoint_off_this_machine_is_flagged() {
        let with = |url: &str| {
            enabled()
                .with_endpoint(Some(Url::parse(url).unwrap()))
                .with_auth_token(Some("token".to_owned()))
        };
        assert!(with("ws://browser:9222/").sends_token_in_plaintext());
        assert!(with("http://10.0.0.2:9222/").sends_token_in_plaintext());
        assert!(!with("wss://browser/").sends_token_in_plaintext());
        assert!(!with("ws://127.0.0.1:9222/").sends_token_in_plaintext());
        assert!(!with("http://localhost:9222/").sends_token_in_plaintext());
        assert!(!with("ws://[::1]:9222/").sends_token_in_plaintext());
        assert!(!enabled().sends_token_in_plaintext(), "no token, nothing to expose");
    }

    #[test]
    fn debug_output_redacts_the_token_and_endpoint_query() {
        let config = enabled()
            .with_endpoint(Some(Url::parse("wss://user:pw@browser:443/?token=secret").unwrap()))
            .with_auth_token(Some("secret-token".to_owned()));
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("secret"), "{rendered}");
        assert!(!rendered.contains("pw"), "{rendered}");
        assert!(rendered.contains("wss://browser"), "{rendered}");
    }
}
