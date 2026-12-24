//! Shared deadline for individual `web_search` provider queries.

use std::future::Future;
use std::time::Duration;

use crate::tool::handler::ToolError;

/// Deadline for a single provider search, including the full response body.
///
/// The shared client only bounds connection setup and the tool scheduler uses a
/// much larger 60s budget, so without this a slow/half-open provider can hold a
/// tool call (and a concurrency permit) open far beyond the useful latency.
pub(super) const WEB_SEARCH_QUERY_TIMEOUT: Duration = Duration::from_secs(10);

/// Runs a provider query under `deadline`, failing fast on expiry.
pub(super) async fn with_query_timeout<F>(deadline: Duration, query: F) -> Result<F::Output, ToolError>
where
    F: Future,
{
    tokio::time::timeout(deadline, query)
        .await
        .map_err(|_| ToolError::Execution(format!("web_search query timed out after {}s", deadline.as_secs())))
}
