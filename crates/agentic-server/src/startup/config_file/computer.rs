//! The `[computer]` configuration-file section.

use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};

use serde::{Deserialize, Serialize};

/// The `[computer]` section: the remote browser for gateway-executed computer actions. The CDP token is read
/// from `AGENTIC_COMPUTER_CDP_TOKEN` only, so it never sits in this file.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ComputerFileConfig {
    /// The browser's CDP endpoint (`ws://`, `wss://`, or `http(s)://` resolved through `/json/version`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cdp_url: Option<String>,
    /// The page a new session opens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_url: Option<String>,
    /// Hosts the browser may load; required when `cdp_url` is set.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_domains: Vec<String>,
    /// Hosts the browser must not load.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub blocked_domains: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_width: Option<NonZeroU32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_height: Option<NonZeroU32>,
    /// Browser sessions open at once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_sessions: Option<NonZeroUsize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<NonZeroU64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_session_lifetime_secs: Option<NonZeroU64>,
}

impl ComputerFileConfig {
    pub(super) fn is_empty(&self) -> bool {
        self.cdp_url.is_none()
            && self.start_url.is_none()
            && self.allowed_domains.is_empty()
            && self.blocked_domains.is_empty()
            && self.display_width.is_none()
            && self.display_height.is_none()
            && self.max_sessions.is_none()
            && self.idle_timeout_secs.is_none()
            && self.max_session_lifetime_secs.is_none()
    }
}
