//! SearchApi provider for `web_search`.
//!
//! Owns request shaping against SearchApi's `GET /api/v1/search` and the mapping of
//! its JSON envelope onto the provider-neutral [`WebSearchProviderResponse`].
//! SearchApi returns Google results (and other engines), so it differs from the
//! other providers in ways the gateway adapts here rather than surfacing to the model:
//!
//! - the API key is sent as a `Authorization: Bearer` header;
//! - domain lists become `site:` / `-site:` operators in the query so Google
//!   spends its result budget on matching hosts, and are still enforced
//!   client-side through [`DomainFilter`] as defense in depth;
//! - `count` is clamped because Google returns up to 10 results per page;
//!   the mapped results are also truncated;
//! - `freshness` maps to `time_period`, and an explicit range to
//!   `time_period_min` / `time_period_max`; SearchApi ignores Google's raw `tbs`;
//! - `language` is mapped to the values SearchApi accepts for `hl` (interface
//!   language) and `lr` (result language), because an unsupported `hl` fails the
//!   whole search (see [`searchapi_hl`] and [`searchapi_lr`]);
//! - recency-filtered responses can carry opaque `https://www.google.com/goto?url=...`
//!   redirect links, which are kept as-is (they redirect to the page); the domain
//!   filter checks those hits against the `domain` field, which holds the real host,
//!   and rejects a redirect without one;
//! - every hit lands in the `web` section and `news` stays empty.

mod language;

use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::Arc;

use serde::Deserialize;

use self::language::{searchapi_hl, searchapi_lr};
use super::args::{Freshness, SearchArgument, SearchScope, WebSearchArguments, clean_string, log_ignored_arguments};
use super::provider::{ProviderErrors, ProviderSettings, failure_from_status};
use super::{
    ApiKey, WebSearchProvider, WebSearchProviderMetadata, WebSearchProviderResponse, WebSearchResult, null_as_default,
    read_response_limited,
};
use crate::config::WebSearchProviderKind;
use crate::tool::domain_policy::DomainFilter;
use crate::tool::handler::ToolError;
use crate::types::tools::WebSearchToolParam;

pub(crate) const SEARCHAPI_API_KEY: &str = WebSearchProviderKind::SearchApi.default_api_key_env();

/// Largest result count per request; Google returns up to 10 results per page
/// and has phased out the `num` parameter.
pub(crate) const SEARCHAPI_MAX_COUNT: u8 = 10;

const SEARCH_PATH: &str = "/api/v1/search";
/// `MM/DD/YYYY`, the format of `time_period_min` and `time_period_max`.
const DATE_FORMAT: &str = "%m/%d/%Y";

#[derive(Debug, Clone)]
pub(crate) struct SearchApiSearchProvider {
    client: Arc<reqwest::Client>,
    api_key: Option<ApiKey>,
    base_url: String,
    max_concurrent_requests: NonZeroUsize,
}

impl SearchApiSearchProvider {
    /// Builds a provider from optional environment-style values: a blank key
    /// counts as unset and fails at execution time; a blank base URL falls back
    /// to SearchApi's public endpoint.
    pub(crate) fn from_values(
        client: Arc<reqwest::Client>,
        api_key: Option<String>,
        base_url: Option<String>,
        max_concurrent_requests: NonZeroUsize,
    ) -> Self {
        let ProviderSettings { api_key, base_url } =
            ProviderSettings::from_values(WebSearchProviderKind::SearchApi, api_key, base_url);
        Self {
            client,
            api_key,
            base_url: base_url.unwrap_or_default(),
            max_concurrent_requests,
        }
    }
}

impl WebSearchProvider for SearchApiSearchProvider {
    fn search<'a>(
        &'a self,
        query: &'a str,
        args: &'a WebSearchArguments,
        config: &'a WebSearchToolParam,
    ) -> Pin<Box<dyn Future<Output = Result<WebSearchProviderResponse, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            let api_key = self.api_key.as_ref().ok_or_else(|| {
                ToolError::Config(format!("{SEARCHAPI_API_KEY} must be set to use the web_search tool"))
            })?;
            let request = SearchApiSearchRequest::from_args_and_config(query, args, config)?;
            let resp = self
                .client
                .get(format!("{}{SEARCH_PATH}", self.base_url))
                .query(&request.query_params())
                .header("Accept", "application/json")
                .bearer_auth(&api_key.0)
                .send()
                .await
                .map_err(|e| ToolError::Execution(format!("SearchApi search request failed: {e}")))?;

            let status = resp.status();
            if !status.is_success() {
                return Err(failure_from_status(resp, WebSearchProviderKind::SearchApi, &ProviderErrors::NONE).await);
            }

            let response_text = read_response_limited(resp, WebSearchProviderKind::SearchApi).await?;
            let response: SearchApiSearchResponse = serde_json::from_str(&response_text)
                .map_err(|e| ToolError::Execution(format!("SearchApi search returned invalid JSON: {e}")))?;

            // SearchApi returns a 200 with `error: "Google didn't return any results."`
            // and no `organic_results` when the search has no hits; treat that as empty.
            if let Some(ref error) = response.error
                && error != "Google didn't return any results."
            {
                return Err(ToolError::Execution(format!("SearchApi reported an error: {error}")));
            }

            Ok(response.into_provider_response(query.trim(), &request))
        })
    }

    fn max_concurrent_requests(&self) -> Option<NonZeroUsize> {
        Some(self.max_concurrent_requests)
    }
}

/// Query parameters for SearchApi's `GET /api/v1/search`, derived from the model's
/// arguments and the request-level tool configuration, plus the client-side
/// [`DomainFilter`] that re-checks the `site:` operators.
#[derive(Debug, PartialEq, Eq)]
struct SearchApiSearchRequest {
    /// The query as sent, including any `site:` operators.
    q: String,
    time_period: Option<&'static str>,
    /// Inclusive bounds of an explicit date range, rendered as [`DATE_FORMAT`].
    time_period_range: Option<(String, String)>,
    gl: Option<String>,
    hl: Option<&'static str>,
    lr: Option<&'static str>,
    safe: Option<&'static str>,
    domain_filter: DomainFilter,
    count: Option<u8>,
}

impl SearchApiSearchRequest {
    fn query_params(&self) -> Vec<(&'static str, &str)> {
        let (time_period_min, time_period_max) = self
            .time_period_range
            .as_ref()
            .map(|(min, max)| (min.as_str(), max.as_str()))
            .unzip();
        // Do not send `num`: Google has phased it out, and SearchApi returns up to 10.
        [
            ("engine", Some("google")),
            ("q", Some(self.q.as_str())),
            ("time_period", self.time_period),
            ("time_period_min", time_period_min),
            ("time_period_max", time_period_max),
            ("gl", self.gl.as_deref()),
            ("hl", self.hl),
            ("lr", self.lr),
            ("safe", self.safe),
        ]
        .into_iter()
        .filter_map(|(name, value)| value.map(|value| (name, value)))
        .collect()
    }

    fn from_args_and_config(
        query: &str,
        args: &WebSearchArguments,
        config: &WebSearchToolParam,
    ) -> Result<Self, ToolError> {
        let scope = SearchScope::from_args_and_config(args, config, Some(SEARCHAPI_MAX_COUNT))?;
        log_ignored_arguments(WebSearchProviderKind::SearchApi, args, config, IGNORED_ARGUMENTS);
        let gl = config
            .user_location
            .as_ref()
            .and_then(|location| clean_string(location.country.as_deref()))
            .or_else(|| args.country.clone())
            .map(|value| value.to_ascii_lowercase());

        let mut q = query.trim().to_owned();
        push_site_operators(
            &mut q,
            scope.include_domains.as_deref(),
            scope.exclude_domains.as_deref(),
        );
        let time_period_range = match args.freshness {
            Some(Freshness::Range { from, to }) => {
                Some((from.format(DATE_FORMAT).to_string(), to.format(DATE_FORMAT).to_string()))
            }
            _ => None,
        };

        Ok(Self {
            q,
            time_period: args.freshness.and_then(searchapi_time_period),
            time_period_range,
            gl,
            hl: args.language.as_deref().and_then(searchapi_hl),
            lr: args.language.as_deref().and_then(searchapi_lr),
            safe: args
                .safesearch
                .as_deref()
                .filter(|value| value.eq_ignore_ascii_case("strict"))
                .map(|_| "active"),
            domain_filter: scope.domain_filter(),
            count: scope.count,
        })
    }
}

/// Appends `site:a OR site:b` for an allowlist or `-site:a -site:b` for a
/// blocklist. A domain containing whitespace could inject other operators, so
/// it is left to the client-side [`DomainFilter`] alone.
fn push_site_operators(q: &mut String, include: Option<&[String]>, exclude: Option<&[String]>) {
    let operand = |domain: &&String| !domain.contains(char::is_whitespace);
    if let Some(include) = include {
        let sites: Vec<String> = include
            .iter()
            .filter(operand)
            .map(|domain| format!("site:{domain}"))
            .collect();
        if !sites.is_empty() {
            q.push(' ');
            q.push_str(&sites.join(" OR "));
        }
    }
    for domain in exclude.unwrap_or_default().iter().filter(operand) {
        q.push_str(" -site:");
        q.push_str(domain);
    }
}

/// You.com-specific arguments have no SearchApi equivalent and are dropped;
/// `boost_domains` has no filtering semantics, so it is dropped too.
const IGNORED_ARGUMENTS: &[SearchArgument] = &[
    SearchArgument::Livecrawl,
    SearchArgument::LivecrawlFormats,
    SearchArgument::CrawlTimeout,
    SearchArgument::BoostDomains,
];

/// Renders a relative freshness filter as SearchApi's `time_period`; a range is
/// sent as `time_period_min` / `time_period_max` instead.
fn searchapi_time_period(freshness: Freshness) -> Option<&'static str> {
    match freshness {
        Freshness::Day => Some("last_day"),
        Freshness::Week => Some("last_week"),
        Freshness::Month => Some("last_month"),
        Freshness::Year => Some("last_year"),
        Freshness::Range { .. } => None,
    }
}

/// SearchApi's `GET /api/v1/search` envelope. Only `organic_results`, `error`,
/// and `search_metadata.total_time_taken` are modeled; other fields are
/// ignored so upstream additions never break the provider.
#[derive(Debug, Default, Deserialize)]
struct SearchApiSearchResponse {
    #[serde(default, deserialize_with = "null_as_default")]
    organic_results: Vec<SearchApiResult>,
    /// Error message; `"Google didn't return any results."` means zero hits.
    #[serde(default)]
    error: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    search_metadata: SearchApiMetadata,
}

#[derive(Debug, Default, Deserialize)]
struct SearchApiMetadata {
    /// Provider-reported latency in seconds.
    #[serde(default)]
    total_time_taken: Option<f64>,
}

/// One SearchApi hit. `position` and display metadata are not modeled.
#[derive(Debug, Default, Deserialize)]
struct SearchApiResult {
    #[serde(default)]
    link: String,
    /// The real host, also when `link` is an opaque `google.com/goto` redirect.
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    snippet: Option<String>,
    /// Human-readable date such as `Dec 1, 2026` or `3 days ago`.
    #[serde(default)]
    date: Option<String>,
}

impl SearchApiResult {
    /// Whether an active domain filter admits this hit. A `google.com/goto`
    /// redirect is checked by its real host in `domain`, and rejected without
    /// one, because its destination cannot be checked.
    fn allowed_by(&self, filter: &DomainFilter) -> bool {
        let link = self.link.trim();
        let is_redirect = url::Url::parse(link)
            .is_ok_and(|url| matches!(url.host_str(), Some("www.google.com" | "google.com")) && url.path() == "/goto");
        if !is_redirect {
            return filter.allows(link);
        }
        clean_string(self.domain.as_deref()).is_some_and(|domain| filter.allows(&format!("https://{domain}/")))
    }
}

impl From<SearchApiResult> for WebSearchResult {
    fn from(result: SearchApiResult) -> Self {
        Self {
            url: result.link.trim().to_owned(),
            title: clean_string(result.title.as_deref()),
            description: clean_string(result.snippet.as_deref()),
            snippets: Vec::new(),
            page_age: clean_string(result.date.as_deref()),
            contents: None,
        }
    }
}

impl SearchApiSearchResponse {
    fn into_provider_response(self, query: &str, request: &SearchApiSearchRequest) -> WebSearchProviderResponse {
        let mut hits = self.organic_results;
        if !request.domain_filter.is_empty() {
            hits.retain(|hit| hit.allowed_by(&request.domain_filter));
        }
        let mut web: Vec<WebSearchResult> = hits.into_iter().map(Into::into).collect();
        if let Some(count) = request.count {
            web.truncate(usize::from(count));
        }
        WebSearchProviderResponse {
            web,
            news: Vec::new(),
            metadata: WebSearchProviderMetadata {
                provider: WebSearchProviderKind::SearchApi,
                query: query.to_owned(),
                search_uuid: None,
                latency: self.search_metadata.total_time_taken,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::tools::{DomainFilters, WebSearchContextSize, WebSearchUserLocation};

    fn build_provider(api_key: Option<&str>, base_url: Option<&str>) -> SearchApiSearchProvider {
        SearchApiSearchProvider::from_values(
            Arc::new(reqwest::Client::new()),
            api_key.map(str::to_owned),
            base_url.map(str::to_owned),
            NonZeroUsize::new(5).unwrap(),
        )
    }

    fn args(json: &str) -> WebSearchArguments {
        WebSearchArguments::from_json(json).unwrap()
    }

    fn build_request(json: &str) -> SearchApiSearchRequest {
        SearchApiSearchRequest::from_args_and_config("q", &args(json), &WebSearchToolParam::default()).unwrap()
    }

    #[test]
    fn provider_debug_is_redacted_and_defaults_base_url() {
        let provider = build_provider(Some("searchapi-super-secret"), None);
        let rendered = format!("{provider:?}");
        assert!(!rendered.contains("searchapi-super-secret"));
        assert!(rendered.contains("ApiKey(<redacted>)"));
        assert_eq!(provider.base_url, "https://www.searchapi.io");
        assert_eq!(provider.max_concurrent_requests(), NonZeroUsize::new(5));

        let provider = build_provider(Some("  "), Some(" https://searchapi.example/// "));
        assert!(provider.api_key.is_none());
        assert_eq!(provider.base_url, "https://searchapi.example");
    }

    #[tokio::test]
    async fn search_without_api_key_names_the_env_var() {
        let provider = build_provider(None, None);
        let error = provider
            .search("q", &args(r#"{"query":"q"}"#), &WebSearchToolParam::default())
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid tool config: SEARCHAPI_API_KEY must be set to use the web_search tool"
        );
    }

    #[test]
    fn request_renders_every_argument_in_searchapi_syntax() {
        let request = SearchApiSearchRequest::from_args_and_config(
            "  rust async  ",
            &args(
                r#"{"query":"rust async","count":7,"freshness":"week","country":"GB","language":"en","safesearch":"strict","livecrawl":"web"}"#,
            ),
            &WebSearchToolParam::default(),
        )
        .unwrap();
        assert_eq!(
            request.query_params(),
            [
                ("engine", "google"),
                ("q", "rust async"),
                ("time_period", "last_week"),
                ("gl", "gb"),
                ("hl", "en"),
                ("lr", "lang_en"),
                ("safe", "active"),
            ]
        );
        assert!(request.domain_filter.is_empty());
        assert_eq!(
            build_request("{\"query\":\"q\"}").query_params(),
            [("engine", "google"), ("q", "q")]
        );
        assert_eq!(build_request(r#"{"query":"q","safesearch":"moderate"}"#).safe, None);
    }

    #[test]
    fn language_is_sent_as_supported_hl_and_lr_values() {
        for (language, expected) in [
            ("ja", &[("hl", "ja"), ("lr", "lang_ja")][..]),
            ("en-GB", &[("hl", "en"), ("lr", "lang_en")]),
            ("he", &[("hl", "iw"), ("lr", "lang_iw")]),
            ("zh-Hant", &[("hl", "zh-tw"), ("lr", "lang_zh-TW")]),
            ("pt-BR", &[("hl", "pt-br"), ("lr", "lang_pt")]),
            // Google has a Swahili interface but no Swahili result restrict.
            ("sw", &[("hl", "sw")]),
            // An unknown language is dropped instead of failing the search.
            ("tlh", &[]),
        ] {
            let request = build_request(&format!(r#"{{"query":"q","language":"{language}"}}"#));
            let mut params = vec![("engine", "google"), ("q", "q")];
            params.extend_from_slice(expected);
            assert_eq!(request.query_params(), params, "language {language:?}");
        }
    }

    #[test]
    fn request_clamps_count_and_applies_context_size_default() {
        assert_eq!(
            build_request(r#"{"query":"q","count":50}"#).count,
            Some(SEARCHAPI_MAX_COUNT)
        );
        assert_eq!(build_request(r#"{"query":"q","count":10}"#).count, Some(10));

        let config = WebSearchToolParam {
            search_context_size: Some(WebSearchContextSize::Low),
            ..WebSearchToolParam::default()
        };
        let request = SearchApiSearchRequest::from_args_and_config("q", &args(r#"{"query":"q"}"#), &config).unwrap();
        assert_eq!(
            request.count.map(u16::from),
            Some(u16::from(WebSearchContextSize::Low.default_count()))
        );

        let error = SearchApiSearchRequest::from_args_and_config(
            "q",
            &args(r#"{"query":"q","count":0}"#),
            &WebSearchToolParam::default(),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid tool config: web_search count must be between 1 and 100"
        );
    }

    #[test]
    fn freshness_renders_time_period_or_its_bounds() {
        for (freshness, time_period) in [
            ("day", "last_day"),
            ("week", "last_week"),
            ("month", "last_month"),
            ("year", "last_year"),
        ] {
            let request = build_request(&format!(r#"{{"query":"q","freshness":"{freshness}"}}"#));
            assert_eq!(
                request.query_params(),
                [("engine", "google"), ("q", "q"), ("time_period", time_period)]
            );
        }

        let request = build_request(r#"{"query":"q","freshness":"2026-01-02to2026-12-31"}"#);
        assert_eq!(
            request.query_params(),
            [
                ("engine", "google"),
                ("q", "q"),
                ("time_period_min", "01/02/2026"),
                ("time_period_max", "12/31/2026"),
            ]
        );
    }

    #[test]
    fn request_renders_domain_lists_as_site_operators() {
        let request = build_request(r#"{"query":"q","include_domains":["docs.rs"," github.com ","bad domain"]}"#);
        assert_eq!(request.q, "q site:docs.rs OR site:github.com");
        assert!(!request.domain_filter.allows("https://example.com/"));

        let request = build_request(r#"{"query":"q","exclude_domains":["a.com","b.com"]}"#);
        assert_eq!(request.q, "q -site:a.com -site:b.com");
        assert!(!request.domain_filter.allows("https://docs.a.com/x"));
        assert!(request.domain_filter.allows("https://c.com/x"));
    }

    #[test]
    fn request_prefers_tool_config_filters_and_location_over_arguments() {
        let config = WebSearchToolParam {
            filters: Some(DomainFilters {
                allowed_domains: Some(vec!["rust-lang.org".to_owned()]),
                blocked_domains: None,
            }),
            user_location: Some(WebSearchUserLocation {
                country: Some("US".to_owned()),
                ..WebSearchUserLocation::default()
            }),
            ..WebSearchToolParam::default()
        };
        let request = SearchApiSearchRequest::from_args_and_config(
            "q",
            &args(r#"{"query":"q","country":"de","include_domains":["example.com"]}"#),
            &config,
        )
        .unwrap();
        assert_eq!(request.gl.as_deref(), Some("us"));
        assert_eq!(request.q, "q site:rust-lang.org");
        assert!(request.domain_filter.allows("https://doc.rust-lang.org/book"));
        assert!(!request.domain_filter.allows("https://example.com/"));
    }

    #[test]
    fn request_rejects_conflicting_domain_lists() {
        for json in [
            r#"{"query":"q","include_domains":["a.com"],"exclude_domains":["b.com"]}"#,
            r#"{"query":"q","include_domains":["a.com"],"boost_domains":["b.com"]}"#,
        ] {
            let error = SearchApiSearchRequest::from_args_and_config("q", &args(json), &WebSearchToolParam::default())
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "invalid tool config: include_domains cannot be combined with exclude_domains or boost_domains"
            );
        }
    }

    #[test]
    fn response_maps_results_and_tolerates_unknown_fields() {
        let response: SearchApiSearchResponse = serde_json::from_str(
            r#"{
                "organic_results": [
                    {
                        "title": " Rust ",
                        "link": " https://www.rust-lang.org/ ",
                        "snippet": "A language",
                        "position": 1,
                        "domain": "rust-lang.org",
                        "displayed_link": "rust-lang.org",
                        "date": "2 days ago"
                    },
                    {"link": "https://example.com/no-title", "title": ""},
                    {"link": "https://docs.rs/tokio"}
                ],
                "search_metadata": {"total_time_taken": 1.25, "id": "abc123"},
                "search_parameters": {"q": "rust"}
            }"#,
        )
        .unwrap();
        let response = response.into_provider_response("rust", &build_request(r#"{"query":"q","count":2}"#));
        assert_eq!(
            response.web,
            vec![
                WebSearchResult {
                    url: "https://www.rust-lang.org/".to_owned(),
                    title: Some("Rust".to_owned()),
                    description: Some("A language".to_owned()),
                    snippets: Vec::new(),
                    page_age: Some("2 days ago".to_owned()),
                    contents: None,
                },
                WebSearchResult {
                    url: "https://example.com/no-title".to_owned(),
                    ..WebSearchResult::default()
                },
            ],
            "results beyond the requested count are truncated"
        );
        assert!(response.news.is_empty());
        assert_eq!(
            serde_json::to_string(&response.metadata).unwrap(),
            r#"{"provider":"searchapi","query":"rust","latency":1.25}"#
        );
    }

    #[test]
    fn response_tolerates_missing_and_null_fields() {
        for body in ["{}", r#"{"organic_results":null,"search_metadata":null}"#] {
            let response: SearchApiSearchResponse = serde_json::from_str(body).unwrap();
            let response = response.into_provider_response("q", &build_request(r#"{"query":"q"}"#));
            assert!(response.web.is_empty());
            assert_eq!(
                serde_json::to_string(&response.metadata).unwrap(),
                r#"{"provider":"searchapi","query":"q"}"#
            );
        }
    }

    #[test]
    fn response_handles_zero_results_error() {
        let response: SearchApiSearchResponse =
            serde_json::from_str(r#"{"error": "Google didn't return any results."}"#).unwrap();
        let response = response.into_provider_response("q", &build_request(r#"{"query":"q"}"#));
        assert!(response.web.is_empty());
    }

    #[test]
    fn response_applies_domain_filter() {
        let response: SearchApiSearchResponse = serde_json::from_str(
            r#"{"organic_results": [
                {"link": "https://docs.example.com/a"},
                {"link": "https://notexample.com/b"},
                {"link": "https://example.com/c"}
            ]}"#,
        )
        .unwrap();
        let response = response.into_provider_response(
            "q",
            &build_request(r#"{"query":"q","include_domains":["example.com"]}"#),
        );
        let urls: Vec<_> = response.web.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(urls, ["https://docs.example.com/a", "https://example.com/c"]);
    }

    #[test]
    fn response_filters_redirect_links_by_their_real_domain() {
        let response = || -> SearchApiSearchResponse {
            serde_json::from_str(
                r#"{"organic_results": [
                    {"link": "https://www.google.com/goto?url=CAES1", "domain": "docs.example.com"},
                    {"link": "https://www.google.com/goto?url=CAES2", "domain": "other.com"},
                    {"link": "https://www.google.com/goto?url=CAES3", "domain": " "}
                ]}"#,
            )
            .unwrap()
        };
        let included = response().into_provider_response(
            "q",
            &build_request(r#"{"query":"q","include_domains":["example.com"]}"#),
        );
        let urls: Vec<_> = included.web.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(urls, ["https://www.google.com/goto?url=CAES1"]);

        let excluded = response().into_provider_response(
            "q",
            &build_request(r#"{"query":"q","exclude_domains":["example.com"]}"#),
        );
        let urls: Vec<_> = excluded.web.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(
            urls,
            ["https://www.google.com/goto?url=CAES2"],
            "a redirect without a domain cannot be checked, so an active filter rejects it"
        );

        let unfiltered = response().into_provider_response("q", &build_request(r#"{"query":"q"}"#));
        assert_eq!(unfiltered.web.len(), 3, "without a filter every redirect is kept");
    }
}
