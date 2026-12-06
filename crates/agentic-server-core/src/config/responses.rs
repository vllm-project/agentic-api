//! Responses resource limits and operator-configured upstream capabilities.

use std::time::Duration;

use super::BackgroundConfig;
use crate::error::Error;

pub const DEFAULT_MAX_RETAINED_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_MAX_UPSTREAM_JSON_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_MAX_UPSTREAM_SSE_LINE_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_MAX_STREAM_EVENT_BYTES: usize = 16 * 1024 * 1024;
/// Default streaming chunk timeout when `STREAMING_CHUNK_TIMEOUT_S` is unset or
/// unparseable. Generous to accommodate long-prefill / high-TTFT workloads.
pub const DEFAULT_STREAMING_TIMEOUT: Duration = Duration::from_secs(600);

pub const MIN_WIRE_HEADROOM_BYTES: usize = 64 * 1024;

pub const MAX_RETAINED_RESPONSE_BYTES_ENV: &str = "AGENTIC_MAX_RETAINED_RESPONSE_BYTES";
pub const MAX_UPSTREAM_JSON_BYTES_ENV: &str = "AGENTIC_MAX_UPSTREAM_JSON_BYTES";
pub const MAX_UPSTREAM_SSE_LINE_BYTES_ENV: &str = "AGENTIC_MAX_UPSTREAM_SSE_LINE_BYTES";
pub const MAX_STREAM_EVENT_BYTES_ENV: &str = "AGENTIC_MAX_STREAM_EVENT_BYTES";
pub const STREAMING_CHUNK_TIMEOUT_S_ENV: &str = "STREAMING_CHUNK_TIMEOUT_S";

/// Parse a `STREAMING_CHUNK_TIMEOUT_S` value into a chunk timeout.
///
/// Falls back to [`DEFAULT_STREAMING_TIMEOUT`] when the value is absent or not a
/// valid non-negative integer. A value of `0` yields `Duration::ZERO`, which
/// disables the per-chunk timeout.
#[must_use]
pub fn parse_streaming_timeout(value: Option<&str>) -> Duration {
    value
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(DEFAULT_STREAMING_TIMEOUT, Duration::from_secs)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResponsesConfig {
    /// Fallback assertion for models without a specific cache mode/TTL override.
    pub prompt_cache_options_supported: bool,
    pub max_retained_bytes: usize,
    pub max_upstream_json_bytes: usize,
    pub max_upstream_sse_line_bytes: usize,
    pub max_stream_event_bytes: usize,
    pub streaming_timeout: Duration,
    pub background: BackgroundConfig,
}

impl Default for ResponsesConfig {
    fn default() -> Self {
        Self {
            prompt_cache_options_supported: false,
            max_retained_bytes: DEFAULT_MAX_RETAINED_RESPONSE_BYTES,
            max_upstream_json_bytes: DEFAULT_MAX_UPSTREAM_JSON_BYTES,
            max_upstream_sse_line_bytes: DEFAULT_MAX_UPSTREAM_SSE_LINE_BYTES,
            max_stream_event_bytes: DEFAULT_MAX_STREAM_EVENT_BYTES,
            streaming_timeout: DEFAULT_STREAMING_TIMEOUT,
            background: BackgroundConfig::default(),
        }
    }
}

impl ResponsesConfig {
    /// Validates internal consistency between configured limits.
    ///
    /// The wire limits (`max_stream_event_bytes`, `max_upstream_sse_line_bytes`,
    /// and `max_upstream_json_bytes`) must exceed `max_retained_bytes` by proportional
    /// wire headroom (`max(MIN_WIRE_HEADROOM_BYTES, max_retained_bytes / 4)`) to account for
    /// JSON serialization overhead, escaping, and message envelopes.
    ///
    /// # Errors
    /// Returns [`Error::Config`] when streaming delivery, upstream line, or JSON limits
    /// cannot admit the retained response plus wire headroom, or the background limits are invalid.
    pub fn validate(&self) -> Result<(), Error> {
        let headroom = MIN_WIRE_HEADROOM_BYTES.max(self.max_retained_bytes / 4);
        let required = self.max_retained_bytes.saturating_add(headroom);
        if self.max_stream_event_bytes < required {
            return Err(Error::Config(format!(
                "max_stream_event_bytes ({}) cannot be smaller than max_retained_bytes ({}) plus headroom ({})",
                self.max_stream_event_bytes, self.max_retained_bytes, required
            )));
        }
        if self.max_upstream_sse_line_bytes < required {
            return Err(Error::Config(format!(
                "max_upstream_sse_line_bytes ({}) cannot be smaller than max_retained_bytes ({}) plus headroom ({})",
                self.max_upstream_sse_line_bytes, self.max_retained_bytes, required
            )));
        }
        if self.max_upstream_json_bytes < required {
            return Err(Error::Config(format!(
                "max_upstream_json_bytes ({}) cannot be smaller than max_retained_bytes ({}) plus headroom ({})",
                self.max_upstream_json_bytes, self.max_retained_bytes, required
            )));
        }
        self.background.validate()
    }
}
