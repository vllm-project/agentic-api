//! Shared search-provider contract, normalized result types, the credential
//! and endpoint cleanup every provider is built with, and the response helpers
//! every provider module reads through.

use std::fmt;
use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;

use futures::StreamExt;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};

use super::args::WebSearchArguments;
use crate::config::WebSearchProviderKind;
use crate::tool::handler::{MAX_GATEWAY_TOOL_OUTPUT_BYTES, ToolError};
use crate::types::tools::WebSearchToolParam;

/// Provider credential whose `Debug` output never contains the secret.
#[derive(Clone)]
pub(crate) struct ApiKey(pub String);

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey(<redacted>)")
    }
}

/// Trims a configured base URL and its trailing slashes; blank counts as unset.
pub(crate) fn clean_base_url(value: &str) -> Option<String> {
    let trimmed = value.trim().trim_end_matches('/');
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// A provider's credential and endpoint, cleaned from environment-style values.
#[derive(Debug, Clone)]
pub(crate) struct ProviderSettings {
    pub(crate) api_key: Option<ApiKey>,
    pub(crate) base_url: Option<String>,
}

impl ProviderSettings {
    /// A blank key counts as unset, so a provider that needs one fails at
    /// execution time. A blank base URL falls back to the provider's public
    /// endpoint, and stays unset for a provider without one.
    pub(crate) fn from_values(kind: WebSearchProviderKind, api_key: Option<String>, base_url: Option<String>) -> Self {
        let api_key = api_key
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(ApiKey);
        let base_url = base_url
            .and_then(|value| clean_base_url(&value))
            .or_else(|| kind.default_base_url().map(str::to_owned));
        Self { api_key, base_url }
    }
}

/// A status a provider answers when the account's balance or plan is used up.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BillingStatus {
    pub(crate) code: u16,
    /// What the status means, read as "<provider> reported <meaning>".
    pub(crate) meaning: &'static str,
}

/// What a provider adds to the shared status mapping in [`failure_from_status`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProviderErrors {
    /// Statuses meaning the account's balance or plan is used up.
    pub(crate) billing_statuses: &'static [BillingStatus],
    /// Headers read after `Retry-After` for a `429`'s retry hint.
    pub(crate) retry_after_headers: &'static [&'static str],
}

impl ProviderErrors {
    /// A provider that adds nothing to the shared mapping.
    pub(crate) const NONE: Self = Self {
        billing_statuses: &[],
        retry_after_headers: &[],
    };
}

/// Maps a non-2xx provider response to an actionable, credential-free error.
///
/// `401`/`403` name the key variable without echoing the upstream body; `429`
/// is reported without retrying (a retry loop would blur the gateway tool
/// timeout) and carries the upstream `Retry-After`, or the provider's own
/// retry header, so the caller can back off; the provider's billing statuses
/// are reported without retrying. Any other status carries the upstream body.
pub(super) async fn failure_from_status(
    resp: reqwest::Response,
    kind: WebSearchProviderKind,
    errors: &ProviderErrors,
) -> ToolError {
    let status = resp.status();
    let name = kind.display_name();
    if let Some(billing) = errors
        .billing_statuses
        .iter()
        .find(|billing| billing.code == status.as_u16())
    {
        return ToolError::Execution(format!(
            "{name} reported {} ({}); the gateway does not retry",
            billing.meaning, billing.code
        ));
    }
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ToolError::Execution(format!(
            "{name} rejected the API key ({status}); check {}",
            kind.default_api_key_env()
        )),
        StatusCode::TOO_MANY_REQUESTS => {
            let retry_after = std::iter::once("retry-after")
                .chain(errors.retry_after_headers.iter().copied())
                .find_map(|header| resp.headers().get(header).and_then(|value| value.to_str().ok()))
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let hint = retry_after.map_or_else(
                || "; no Retry-After header was provided".to_owned(),
                |value| format!("; retry after {value}"),
            );
            ToolError::Execution(format!(
                "{name} rate limited the request ({status}); the gateway does not retry{hint}"
            ))
        }
        _ => {
            let body = read_response_limited(resp, kind).await.unwrap_or_default();
            ToolError::Execution(format!("{name} returned {status}: {body}"))
        }
    }
}

/// A search backend behind `web_search`.
///
/// Implementations shape one provider request per query and normalize the
/// response into [`WebSearchProviderResponse`]; the handler owns fan-out,
/// concurrency, and the model-facing output shape.
pub(crate) trait WebSearchProvider: std::fmt::Debug + Send + Sync {
    fn search<'a>(
        &'a self,
        query: &'a str,
        args: &'a WebSearchArguments,
        config: &'a WebSearchToolParam,
    ) -> Pin<Box<dyn Future<Output = Result<WebSearchProviderResponse, ToolError>> + Send + 'a>>;

    /// Provider-imposed ceiling on concurrent requests, if any. The handler
    /// never schedules more queries at once than this allows.
    fn max_concurrent_requests(&self) -> Option<NonZeroUsize> {
        None
    }
}

/// One normalized search hit. Serialized field names are the model-facing
/// contract and reuse You.com's wire names; `url` is empty when the provider
/// omitted it, and empty/`None` fields are not serialized. Fields outside this
/// struct (cosmetic `thumbnail_url` / `favicon_url`, unknown keys) are dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WebSearchResult {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, deserialize_with = "null_as_default", skip_serializing_if = "Vec::is_empty")]
    pub snippets: Vec<String>,
    /// Kept as `page_age` (You.com's wire name) so existing model-facing output
    /// is unchanged; a provider-neutral name is deferred to the first provider
    /// that needs it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_age: Option<String>,
    /// Live-crawled page body, present when the provider fetched the page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contents: Option<WebSearchPageContents>,
}

/// Live-crawled page body in the formats the provider returned.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WebSearchPageContents {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
    #[serde(default, deserialize_with = "null_as_default", skip_serializing_if = "Vec::is_empty")]
    pub highlights: Vec<String>,
}

/// Per-query provider metadata echoed to the model as `metadata[]`.
///
/// `provider` is serialized for every backend except the default You.com, so
/// existing consumers and recordings keep the exact You.com shape (`query`,
/// `search_uuid`, `latency`) while alternative providers are visible to the
/// model (#291 Q5).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct WebSearchProviderMetadata {
    #[serde(skip_serializing_if = "WebSearchProviderKind::is_you")]
    pub provider: WebSearchProviderKind,
    pub query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_uuid: Option<String>,
    /// Provider-reported latency in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency: Option<f64>,
}

/// Normalized response for a single query.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WebSearchProviderResponse {
    pub web: Vec<WebSearchResult>,
    pub news: Vec<WebSearchResult>,
    pub metadata: WebSearchProviderMetadata,
}

/// Deserializes an explicit JSON `null` as the field's default instead of
/// failing, so a degenerate provider response cannot fail the whole search.
pub(crate) use crate::utils::common::null_as_default;

/// Reads a provider HTTP response body, failing as soon as it exceeds
/// [`MAX_GATEWAY_TOOL_OUTPUT_BYTES`] so an oversized provider reply is never
/// buffered in full. Every provider module reads its responses through here.
pub(super) async fn read_response_limited(
    resp: reqwest::Response,
    provider: WebSearchProviderKind,
) -> Result<String, ToolError> {
    let mut stream = resp.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk
            .map_err(|error| ToolError::Execution(format!("failed to read {provider} search response: {error}")))?;
        if chunk.len() > MAX_GATEWAY_TOOL_OUTPUT_BYTES.saturating_sub(body.len()) {
            return Err(ToolError::Execution(format!(
                "{provider} search response exceeded {MAX_GATEWAY_TOOL_OUTPUT_BYTES} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|_| ToolError::Execution(format!("{provider} search response was not valid UTF-8")))
}
