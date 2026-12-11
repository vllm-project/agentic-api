//! SpecStream Search API provider for `web_search`.
//!
//! Owns request shaping against SpecStream's `GET /v1/web-search` and the
//! mapping of its JSON envelope onto the provider-neutral
//! [`WebSearchProviderResponse`]. SpecStream differs from the other providers
//! in ways the gateway adapts here rather than surfacing to the model:
//!
//! - the request is a query string and the API key is sent only as an
//!   `Authorization: Bearer` header;
//! - every query is one `speed=fast` web search, the tier that returns the
//!   engines' results with their snippets and skips the answer and rows the
//!   gateway does not read, so every hit lands in the `web` section and `news`
//!   stays empty;
//! - `num` is always sent, so the result count and the price of a call are
//!   fixed (SpecStream charges per started block of 10 results); an unset
//!   `count` asks for [`SPECSTREAM_DEFAULT_RESULTS`];
//! - `include_domains` is forwarded server-side only when every entry is a bare
//!   host name and at most [`SPECSTREAM_MAX_DOMAINS`] entries are set; larger or
//!   path-scoped allowlists are enforced client-side by [`DomainFilter`] alone
//!   so server-side truncation never hides allowed domains. `exclude_domains`
//!   forwards up to [`SPECSTREAM_MAX_DOMAINS`] host names and [`DomainFilter`]
//!   still drops any remaining blocked entries. `boost_domains` forwards up to
//!   [`SPECSTREAM_MAX_DOMAINS`] host names (no client-side fallback exists).
//! - `country` and `language` are sent as two-letter codes and `safesearch` as
//!   `safe`;
//! - `freshness` is dropped: SpecStream takes dates only as `after:` /
//!   `before:` operators inside the query text, and the gateway does not
//!   rewrite the model's query. The You.com-specific arguments are dropped too.
//!
//! `Accept-Encoding` is deliberately never sent: the core `reqwest` build has no
//! `gzip` feature, so a compressed body could not be decoded.

use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::Arc;

use serde::Deserialize;

use super::args::{
    SearchArgument, SearchScope, WebSearchArguments, clean_string, clean_vec, log_ignored_arguments,
    retain_allowed_results,
};
use super::provider::{BillingStatus, ProviderErrors, ProviderSettings, failure_from_status};
use super::{
    ApiKey, WebSearchProvider, WebSearchProviderMetadata, WebSearchProviderResponse, WebSearchResult, null_as_default,
    read_response_limited,
};
use crate::config::WebSearchProviderKind;
use crate::tool::domain_policy::{DomainFilter, validate_domain_entry};
use crate::tool::handler::ToolError;
use crate::types::tools::WebSearchToolParam;

pub(crate) const SPECSTREAM_API_KEY: &str = WebSearchProviderKind::Specstream.default_api_key_env();

/// Results asked for when the model sets no `count`.
pub(crate) const SPECSTREAM_DEFAULT_RESULTS: u8 = 10;

/// Most entries SpecStream accepts in each domain list.
pub(crate) const SPECSTREAM_MAX_DOMAINS: usize = 20;

const SEARCH_PATH: &str = "/v1/web-search";
/// The engines' results and snippets only; the default tier also writes an
/// answer from the pages and costs more.
const SPEED: &str = "fast";
const SAFE_LEVELS: &[&str] = &["off", "moderate", "strict"];
/// SpecStream answers `402` when the balance is empty or the call would go
/// over the account's monthly spending limit.
const ERRORS: ProviderErrors = ProviderErrors {
    billing_statuses: &[BillingStatus {
        code: 402,
        meaning: "the balance is empty or the monthly spending limit is reached",
    }],
    retry_after_headers: &[],
};

#[derive(Debug, Clone)]
pub(crate) struct SpecstreamSearchProvider {
    client: Arc<reqwest::Client>,
    api_key: Option<ApiKey>,
    base_url: String,
    max_concurrent_requests: NonZeroUsize,
}

impl SpecstreamSearchProvider {
    /// Builds a provider from optional environment-style values: a blank key
    /// counts as unset and fails at execution time; a blank base URL falls back
    /// to SpecStream's public endpoint.
    pub(crate) fn from_values(
        client: Arc<reqwest::Client>,
        api_key: Option<String>,
        base_url: Option<String>,
        max_concurrent_requests: NonZeroUsize,
    ) -> Self {
        let ProviderSettings { api_key, base_url } =
            ProviderSettings::from_values(WebSearchProviderKind::Specstream, api_key, base_url);
        Self {
            client,
            api_key,
            base_url: base_url.unwrap_or_default(),
            max_concurrent_requests,
        }
    }

    fn request_builder(&self, api_key: &ApiKey, request: &SpecstreamSearchRequest) -> reqwest::RequestBuilder {
        self.client
            .get(format!("{}{SEARCH_PATH}", self.base_url))
            .query(&request.query_params())
            .header("Accept", "application/json")
            .bearer_auth(&api_key.0)
    }
}

impl WebSearchProvider for SpecstreamSearchProvider {
    fn search<'a>(
        &'a self,
        query: &'a str,
        args: &'a WebSearchArguments,
        config: &'a WebSearchToolParam,
    ) -> Pin<Box<dyn Future<Output = Result<WebSearchProviderResponse, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            let api_key = self.api_key.as_ref().ok_or_else(|| {
                ToolError::Config(format!("{SPECSTREAM_API_KEY} must be set to use the web_search tool"))
            })?;
            let request = SpecstreamSearchRequest::from_args_and_config(query, args, config)?;
            let resp = self
                .request_builder(api_key, &request)
                .send()
                .await
                .map_err(|e| ToolError::Execution(format!("SpecStream search request failed: {e}")))?;

            let status = resp.status();
            if !status.is_success() {
                if status == reqwest::StatusCode::SERVICE_UNAVAILABLE
                    && let Some(retry_after) = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|value| value.to_str().ok())
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                {
                    return Err(ToolError::Execution(format!(
                        "{} rate limited the request ({status}); the gateway does not retry; retry after {retry_after}",
                        WebSearchProviderKind::Specstream.display_name()
                    )));
                }
                return Err(failure_from_status(resp, WebSearchProviderKind::Specstream, &ERRORS).await);
            }

            let response_text = read_response_limited(resp, WebSearchProviderKind::Specstream).await?;
            let response: SpecstreamSearchResponse = serde_json::from_str(&response_text)
                .map_err(|e| ToolError::Execution(format!("SpecStream search returned invalid JSON: {e}")))?;
            Ok(response.into_provider_response(&request.query, &request.domain_filter))
        })
    }

    fn max_concurrent_requests(&self) -> Option<NonZeroUsize> {
        Some(self.max_concurrent_requests)
    }
}

/// Query parameters for SpecStream's `GET /v1/web-search`, derived from the
/// model's arguments and the request-level tool configuration, plus the
/// client-side [`DomainFilter`] that re-checks SpecStream's own filtering.
#[derive(Debug, PartialEq, Eq)]
struct SpecstreamSearchRequest {
    query: String,
    num: u8,
    country: Option<String>,
    language: Option<String>,
    safe: Option<String>,
    include_domains: Vec<String>,
    exclude_domains: Vec<String>,
    boost_domains: Vec<String>,
    domain_filter: DomainFilter,
}

impl SpecstreamSearchRequest {
    fn query_params(&self) -> Vec<(&'static str, String)> {
        let mut params = vec![
            ("q", self.query.clone()),
            ("num", self.num.to_string()),
            ("speed", SPEED.to_owned()),
        ];
        let optional = [
            ("country", self.country.clone()),
            ("language", self.language.clone()),
            ("safe", self.safe.clone()),
        ];
        params.extend(
            optional
                .into_iter()
                .filter_map(|(name, value)| value.map(|value| (name, value))),
        );
        let lists = [
            ("include_domains", &self.include_domains),
            ("exclude_domains", &self.exclude_domains),
            ("boost_domains", &self.boost_domains),
        ];
        params.extend(
            lists
                .into_iter()
                .filter(|(_, domains)| !domains.is_empty())
                .map(|(name, domains)| (name, domains.join(","))),
        );
        params
    }

    fn from_args_and_config(
        query: &str,
        args: &WebSearchArguments,
        config: &WebSearchToolParam,
    ) -> Result<Self, ToolError> {
        let scope = SearchScope::from_args_and_config(args, config, None)?;
        log_ignored_arguments(WebSearchProviderKind::Specstream, args, config, IGNORED_ARGUMENTS);
        let country = config
            .user_location
            .as_ref()
            .and_then(|location| clean_string(location.country.as_deref()))
            .or_else(|| args.country.clone())
            .and_then(|value| two_letter_code(&value))
            .map(|value| value.to_ascii_uppercase());
        Ok(Self {
            query: query.trim().to_owned(),
            num: scope.count.unwrap_or(SPECSTREAM_DEFAULT_RESULTS),
            country,
            // SpecStream takes ISO 639-1 only, so `en-GB` is sent as `en`.
            language: args
                .language
                .as_deref()
                .and_then(|value| value.split(['-', '_']).next())
                .and_then(two_letter_code),
            safe: args
                .safesearch
                .as_deref()
                .map(str::to_ascii_lowercase)
                .filter(|value| SAFE_LEVELS.contains(&value.as_str())),
            include_domains: specstream_include_domains(scope.include_domains.as_deref()),
            exclude_domains: specstream_domains(scope.exclude_domains.as_deref()),
            boost_domains: specstream_domains(clean_vec(args.boost_domains.as_deref()).as_deref()),
            domain_filter: scope.domain_filter(),
        })
    }
}

/// `value` lowercased when it is two ASCII letters, the form SpecStream's
/// `country` and `language` take; anything else is not sent.
fn two_letter_code(value: &str) -> Option<String> {
    let value = value.trim();
    (value.len() == 2 && value.bytes().all(|byte| byte.is_ascii_alphabetic())).then(|| value.to_ascii_lowercase())
}

/// Allowlist entries forwarded server-side to SpecStream.
///
/// Forwarding a truncated or partial allowlist narrows SpecStream's server-side
/// results so domains beyond [`SPECSTREAM_MAX_DOMAINS`] (or path-scoped entries)
/// would never reach the client-side [`DomainFilter`]. When the full allowlist
/// cannot be expressed server-side, omit `include_domains` and let
/// [`DomainFilter`] enforce every declared entry.
fn specstream_include_domains(domains: Option<&[String]>) -> Vec<String> {
    let all = domains.unwrap_or_default();
    if all.is_empty() {
        return Vec::new();
    }
    if all.len() > SPECSTREAM_MAX_DOMAINS || all.iter().any(|domain| validate_domain_entry(domain).is_err()) {
        tracing::debug!(
            declared = all.len(),
            "leaving web_search allowlist to the gateway DomainFilter because SpecStream cannot apply it without narrowing"
        );
        return Vec::new();
    }
    all.iter().map(|domain| domain.trim().to_owned()).collect()
}

/// The part of a blocklist or boost list SpecStream applies server-side: the
/// first [`SPECSTREAM_MAX_DOMAINS`] bare host names. For `exclude_domains`,
/// entries past the limit or with a scheme/path are still dropped by the
/// client-side [`DomainFilter`]; for `boost_domains`, SpecStream applies at
/// most [`SPECSTREAM_MAX_DOMAINS`] host names with no client-side fallback.
fn specstream_domains(domains: Option<&[String]>) -> Vec<String> {
    let all = domains.unwrap_or_default();
    let forwarded: Vec<String> = all
        .iter()
        .filter(|domain| validate_domain_entry(domain).is_ok())
        .take(SPECSTREAM_MAX_DOMAINS)
        .map(|domain| domain.trim().to_owned())
        .collect();
    if forwarded.len() < all.len() {
        tracing::debug!(
            declared = all.len(),
            forwarded = forwarded.len(),
            "left web_search domain entries SpecStream cannot take to the gateway filter"
        );
    }
    forwarded
}

/// `freshness` has no SpecStream parameter (dates are query operators), and
/// the You.com-specific arguments have no SpecStream equivalent.
const IGNORED_ARGUMENTS: &[SearchArgument] = &[
    SearchArgument::Freshness,
    SearchArgument::Livecrawl,
    SearchArgument::LivecrawlFormats,
    SearchArgument::CrawlTimeout,
];

/// SpecStream's `{"ok": true, "data": {...}}` envelope. Only `sources`,
/// `request_id`, and `took_ms` are modeled; the answer, rows, and unknown keys
/// are ignored so upstream additions never break the provider.
#[derive(Debug, Default, Deserialize)]
struct SpecstreamSearchResponse {
    #[serde(default, deserialize_with = "null_as_default")]
    data: SpecstreamSearchPage,
}

#[derive(Debug, Default, Deserialize)]
struct SpecstreamSearchPage {
    #[serde(default, deserialize_with = "null_as_default")]
    sources: Vec<SpecstreamSource>,
    #[serde(default)]
    request_id: Option<String>,
    /// Provider-reported latency in milliseconds.
    #[serde(default)]
    took_ms: Option<f64>,
}

/// One SpecStream source. `published` is the page's publish date when known;
/// `site`, `read_at`, and the other fields are not modeled.
#[derive(Debug, Default, Deserialize)]
struct SpecstreamSource {
    #[serde(default)]
    url: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    snippet: Option<String>,
    #[serde(default)]
    published: Option<String>,
}

impl From<SpecstreamSource> for WebSearchResult {
    fn from(source: SpecstreamSource) -> Self {
        Self {
            url: source.url.trim().to_owned(),
            title: clean_string(source.title.as_deref()),
            description: clean_string(source.snippet.as_deref()),
            snippets: Vec::new(),
            page_age: clean_string(source.published.as_deref()),
            contents: None,
        }
    }
}

impl SpecstreamSearchResponse {
    fn into_provider_response(self, query: &str, domain_filter: &DomainFilter) -> WebSearchProviderResponse {
        let SpecstreamSearchPage {
            sources,
            request_id,
            took_ms,
        } = self.data;
        let mut web: Vec<WebSearchResult> = sources
            .into_iter()
            .map(WebSearchResult::from)
            .filter(|result| !result.url.is_empty())
            .collect();
        retain_allowed_results(domain_filter, &mut web);
        WebSearchProviderResponse {
            web,
            news: Vec::new(),
            metadata: WebSearchProviderMetadata {
                provider: WebSearchProviderKind::Specstream,
                query: query.to_owned(),
                search_uuid: clean_string(request_id.as_deref()),
                latency: took_ms.map(|took_ms| took_ms / 1000.0),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_request(json: &str) -> SpecstreamSearchRequest {
        SpecstreamSearchRequest::from_args_and_config(
            "q",
            &WebSearchArguments::from_json(json).unwrap(),
            &WebSearchToolParam::default(),
        )
        .unwrap()
    }

    fn params(request: &SpecstreamSearchRequest) -> Vec<(&'static str, String)> {
        request.query_params()
    }

    #[test]
    fn request_targets_the_search_endpoint_with_a_bearer_key() {
        let provider = SpecstreamSearchProvider::from_values(
            Arc::new(reqwest::Client::new()),
            Some("k".to_owned()),
            None,
            NonZeroUsize::new(5).unwrap(),
        );
        let request = provider
            .request_builder(provider.api_key.as_ref().unwrap(), &build_request(r#"{"query":"q"}"#))
            .build()
            .unwrap();
        assert_eq!(request.method(), reqwest::Method::GET);
        assert_eq!(
            request.url().as_str(),
            "https://api.specstream.ai/v1/web-search?q=q&num=10&speed=fast"
        );
        assert_eq!(request.headers()["Authorization"], "Bearer k");
        assert!(request.headers().get("Accept-Encoding").is_none());
    }

    #[test]
    fn request_renders_every_argument_in_specstream_syntax() {
        let request = SpecstreamSearchRequest::from_args_and_config(
            "  rust async  ",
            &WebSearchArguments::from_json(
                r#"{"query":"rust async","count":7,"freshness":"week","language":"en-GB","safesearch":"Strict","country":"gb","livecrawl":"web","exclude_domains":[" Spam.example ", ""],"boost_domains":["docs.rs"]}"#,
            )
            .unwrap(),
            &WebSearchToolParam::default(),
        )
        .unwrap();
        assert_eq!(
            params(&request),
            vec![
                ("q", "rust async".to_owned()),
                ("num", "7".to_owned()),
                ("speed", "fast".to_owned()),
                ("country", "GB".to_owned()),
                ("language", "en".to_owned()),
                ("safe", "strict".to_owned()),
                ("exclude_domains", "Spam.example".to_owned()),
                ("boost_domains", "docs.rs".to_owned()),
            ],
            "freshness and the You.com arguments are not forwarded"
        );
        assert!(!request.domain_filter.allows("https://spam.example/x"));
        assert!(request.domain_filter.allows("https://other.org/x"));
    }

    #[test]
    fn request_drops_values_specstream_does_not_take() {
        let request = build_request(r#"{"query":"q","language":"zh-Hans","country":"Germany","safesearch":"high"}"#);
        assert_eq!(request.language.as_deref(), Some("zh"));
        assert_eq!(request.country, None);
        assert_eq!(request.safe, None);

        let request = build_request(r#"{"query":"q","language":"english"}"#);
        assert_eq!(request.language, None);
    }

    #[test]
    fn request_skips_narrowing_allowlists_and_caps_other_domain_lists_at_twenty() {
        let request = build_request(r#"{"query":"q","include_domains":["docs.rs","https://github.com/rust-lang"]}"#);
        assert!(
            request.include_domains.is_empty(),
            "path/scheme allowlists must not be narrowed server-side"
        );
        assert!(request.domain_filter.allows("https://docs.rs/tokio"));
        assert!(!request.domain_filter.allows("https://example.com/"));

        let domains: Vec<String> = (0..22).map(|i| format!("\"d{i}.com\"")).collect();
        let request = build_request(&format!(r#"{{"query":"q","include_domains":[{}]}}"#, domains.join(",")));
        assert!(
            request.include_domains.is_empty(),
            "allowlists exceeding 20 domains must not be truncated server-side"
        );
        assert!(request.domain_filter.allows("https://d21.com/x"));
        assert!(!request.domain_filter.allows("https://other.com/x"));

        let request = build_request(&format!(r#"{{"query":"q","exclude_domains":[{}]}}"#, domains.join(",")));
        assert_eq!(request.exclude_domains.len(), SPECSTREAM_MAX_DOMAINS);
        assert_eq!(request.exclude_domains[19], "d19.com");
        assert!(
            !request.domain_filter.allows("https://d21.com/x"),
            "entries past the twentieth are still filtered by the gateway"
        );
    }

    #[test]
    fn response_maps_sources_and_tolerates_unknown_fields() {
        let response: SpecstreamSearchResponse = serde_json::from_str(
            r#"{
                "ok": true,
                "data": {
                    "id": "s_1",
                    "request_id": "req_123",
                    "query": "rust",
                    "answer": null,
                    "sources": [
                        {
                            "url": " https://www.rust-lang.org/ ",
                            "title": " Rust ",
                            "site": "rust-lang.org",
                            "snippet": " A language empowering everyone ",
                            "published": "2026-01-02",
                            "read_at": "2026-12-01T10:00:00Z"
                        },
                        {"url": "https://example.com/no-date", "title": "", "snippet": "text", "published": null},
                        {"url": "", "title": "no url", "snippet": "x"}
                    ],
                    "took_ms": 1250,
                    "price_usd": 0.001
                }
            }"#,
        )
        .unwrap();
        let response = response.into_provider_response("rust", &DomainFilter::default());
        assert_eq!(
            response.web,
            vec![
                WebSearchResult {
                    url: "https://www.rust-lang.org/".to_owned(),
                    title: Some("Rust".to_owned()),
                    description: Some("A language empowering everyone".to_owned()),
                    snippets: Vec::new(),
                    page_age: Some("2026-01-02".to_owned()),
                    contents: None,
                },
                WebSearchResult {
                    url: "https://example.com/no-date".to_owned(),
                    description: Some("text".to_owned()),
                    ..WebSearchResult::default()
                },
            ]
        );
        assert!(response.news.is_empty());
        assert_eq!(
            serde_json::to_string(&response.metadata).unwrap(),
            r#"{"provider":"specstream","query":"rust","search_uuid":"req_123","latency":1.25}"#
        );
    }

    #[test]
    fn response_tolerates_missing_and_null_fields() {
        for body in [
            "{}",
            r#"{"ok":true,"data":null}"#,
            r#"{"data":{"sources":null,"took_ms":null}}"#,
        ] {
            let response: SpecstreamSearchResponse = serde_json::from_str(body).unwrap();
            let response = response.into_provider_response("q", &DomainFilter::default());
            assert!(response.web.is_empty());
            assert_eq!(
                serde_json::to_string(&response.metadata).unwrap(),
                r#"{"provider":"specstream","query":"q"}"#
            );
        }
    }
}
