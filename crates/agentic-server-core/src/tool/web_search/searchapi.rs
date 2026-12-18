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
//! - `freshness` maps to Google's `tbs=qdr:*`; an explicit range becomes
//!   `after:` / `before:` operators because a custom `tbs` range is not passed through;
//! - `language` sets both `hl` (interface language) and, for the languages
//!   Google can restrict results to, `lr=lang_xx` (see [`searchapi_lr`]);
//! - recency-filtered responses can carry opaque `https://www.google.com/goto?url=...`
//!   redirect links, which are kept as-is (they redirect to the page); the domain
//!   filter checks those hits against the `domain` field, which holds the real host;
//! - every hit lands in the `web` section and `news` stays empty.

use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::Arc;

use serde::Deserialize;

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
const DATE_FORMAT: &str = "%Y-%m-%d";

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
    /// The query as sent, including any `site:` and date operators.
    q: String,
    tbs: Option<&'static str>,
    gl: Option<String>,
    hl: Option<String>,
    lr: Option<&'static str>,
    safe: Option<&'static str>,
    domain_filter: DomainFilter,
    count: Option<u8>,
}

impl SearchApiSearchRequest {
    fn query_params(&self) -> Vec<(&'static str, String)> {
        let mut params = vec![("engine", "google".to_owned()), ("q", self.q.clone())];
        // Do not send `num`: Google has phased it out, and SearchApi returns up to 10.
        if let Some(tbs) = self.tbs {
            params.push(("tbs", tbs.to_owned()));
        }
        if let Some(gl) = &self.gl {
            params.push(("gl", gl.clone()));
        }
        if let Some(hl) = &self.hl {
            params.push(("hl", hl.clone()));
        }
        if let Some(lr) = self.lr {
            params.push(("lr", lr.to_owned()));
        }
        if let Some(safe) = self.safe {
            params.push(("safe", safe.to_owned()));
        }
        params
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

        // Date operators go before the `site:` list: Google ignores terms past
        // the 32nd word, and unlike domains they are not re-checked client-side.
        let mut q = query.trim().to_owned();
        let tbs = match args.freshness {
            Some(Freshness::Range { from, to }) => {
                // Google's `before:` is exclusive, so the inclusive range end is widened by a day.
                let before = to.succ_opt().unwrap_or(to);
                q.push_str(" after:");
                q.push_str(&from.format(DATE_FORMAT).to_string());
                q.push_str(" before:");
                q.push_str(&before.format(DATE_FORMAT).to_string());
                None
            }
            Some(freshness) => searchapi_tbs(freshness),
            None => None,
        };
        push_site_operators(
            &mut q,
            scope.include_domains.as_deref(),
            scope.exclude_domains.as_deref(),
        );

        Ok(Self {
            q,
            tbs,
            gl,
            hl: args.language.clone(),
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

/// Renders a relative freshness filter as Google's `tbs` value; a range is
/// expressed as query operators instead and has no `tbs`.
fn searchapi_tbs(freshness: Freshness) -> Option<&'static str> {
    match freshness {
        Freshness::Day => Some("qdr:d"),
        Freshness::Week => Some("qdr:w"),
        Freshness::Month => Some("qdr:m"),
        Freshness::Year => Some("qdr:y"),
        Freshness::Range { .. } => None,
    }
}

/// Google's documented `lr` result-language restricts, as
/// `(primary language subtag, lr value)`. Hebrew is `lang_iw` and Norwegian is
/// `lang_no` in Google's list; Chinese is split by [`searchapi_lr`] instead.
const GOOGLE_RESULT_LANGUAGES: [(&str, &str); 36] = [
    ("ar", "lang_ar"),
    ("bg", "lang_bg"),
    ("ca", "lang_ca"),
    ("cs", "lang_cs"),
    ("da", "lang_da"),
    ("de", "lang_de"),
    ("el", "lang_el"),
    ("en", "lang_en"),
    ("es", "lang_es"),
    ("et", "lang_et"),
    ("fi", "lang_fi"),
    ("fr", "lang_fr"),
    ("hr", "lang_hr"),
    ("hu", "lang_hu"),
    ("id", "lang_id"),
    ("is", "lang_is"),
    ("it", "lang_it"),
    ("he", "lang_iw"),
    ("iw", "lang_iw"),
    ("ja", "lang_ja"),
    ("ko", "lang_ko"),
    ("lt", "lang_lt"),
    ("lv", "lang_lv"),
    ("nl", "lang_nl"),
    ("no", "lang_no"),
    ("nb", "lang_no"),
    ("nn", "lang_no"),
    ("pl", "lang_pl"),
    ("pt", "lang_pt"),
    ("ro", "lang_ro"),
    ("ru", "lang_ru"),
    ("sk", "lang_sk"),
    ("sl", "lang_sl"),
    ("sr", "lang_sr"),
    ("sv", "lang_sv"),
    ("tr", "lang_tr"),
];

/// Maps a BCP 47 language tag to Google's `lr` result-language restrict, so
/// `language: "ja"` returns Japanese pages rather than only a Japanese
/// interface (`hl`). Chinese becomes `lang_zh-TW` for a `TW`, `HK` or `MO`
/// region or the `Hant` script and `lang_zh-CN` otherwise. A language Google
/// cannot restrict to is sent as `hl` only.
fn searchapi_lr(language: &str) -> Option<&'static str> {
    let normalized = language.trim().replace('_', "-").to_ascii_lowercase();
    let mut subtags = normalized.split('-');
    let primary = subtags.next()?;
    if primary == "zh" {
        let traditional = subtags.any(|subtag| matches!(subtag, "tw" | "hk" | "mo" | "hant"));
        return Some(if traditional { "lang_zh-TW" } else { "lang_zh-CN" });
    }
    let lr = GOOGLE_RESULT_LANGUAGES
        .iter()
        .find(|(code, _)| *code == primary)
        .map(|(_, lr)| *lr);
    if lr.is_none() {
        tracing::debug!(
            language,
            "web_search language has no Google lr restrict; sending hl only"
        );
    }
    lr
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
    /// The URL the domain filter checks: the link itself, or the real host for a
    /// `google.com/goto` redirect, whose own host would never match a filter.
    fn filter_url(&self) -> String {
        let link = self.link.trim();
        let is_redirect =
            url::Url::parse(link).is_ok_and(|url| url.host_str() == Some("www.google.com") && url.path() == "/goto");
        match self.domain.as_deref().map(str::trim) {
            Some(domain) if is_redirect && !domain.is_empty() => format!("https://{domain}/"),
            _ => link.to_owned(),
        }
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
            hits.retain(|hit| request.domain_filter.allows(&hit.filter_url()));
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
                ("tbs", "qdr:w"),
                ("gl", "gb"),
                ("hl", "en"),
                ("lr", "lang_en"),
                ("safe", "active"),
            ]
            .map(|(key, value)| (key, value.to_owned()))
        );
        assert!(request.domain_filter.is_empty());
        assert_eq!(
            build_request("{\"query\":\"q\"}").query_params(),
            [("engine", "google".to_owned()), ("q", "q".to_owned())]
        );
        assert_eq!(build_request(r#"{"query":"q","safesearch":"moderate"}"#).safe, None);
    }

    #[test]
    fn language_maps_to_google_result_language_restrict() {
        let request = build_request(r#"{"query":"q","language":"ja"}"#);
        assert_eq!(request.hl.as_deref(), Some("ja"));
        assert_eq!(request.lr, Some("lang_ja"));

        assert_eq!(searchapi_lr("en-GB"), Some("lang_en"));
        assert_eq!(searchapi_lr(" PT_br "), Some("lang_pt"));
        assert_eq!(searchapi_lr("he"), Some("lang_iw"));
        assert_eq!(searchapi_lr("nb-NO"), Some("lang_no"));
        assert_eq!(searchapi_lr("sv-SE"), Some("lang_sv"));
        assert_eq!(searchapi_lr("zh"), Some("lang_zh-CN"));
        assert_eq!(searchapi_lr("zh-Hans-CN"), Some("lang_zh-CN"));
        assert_eq!(searchapi_lr("zh-TW"), Some("lang_zh-TW"));
        assert_eq!(searchapi_lr("zh-Hant"), Some("lang_zh-TW"));
        assert_eq!(searchapi_lr("zh_hk"), Some("lang_zh-TW"));

        // A language Google cannot restrict results to keeps `hl` and sends no `lr`.
        let request = build_request(r#"{"query":"q","language":"vi"}"#);
        assert_eq!(request.hl.as_deref(), Some("vi"));
        assert_eq!(request.lr, None);
        assert!(!request.query_params().iter().any(|(key, _)| *key == "lr"));
        assert_eq!(searchapi_lr(""), None);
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
    fn freshness_renders_tbs_or_date_operators() {
        assert_eq!(searchapi_tbs(Freshness::Day), Some("qdr:d"));
        assert_eq!(searchapi_tbs(Freshness::Week), Some("qdr:w"));
        assert_eq!(searchapi_tbs(Freshness::Month), Some("qdr:m"));
        assert_eq!(searchapi_tbs(Freshness::Year), Some("qdr:y"));

        let request = build_request(r#"{"query":"q","freshness":"2026-01-02to2026-12-31"}"#);
        assert_eq!(request.q, "q after:2026-01-02 before:2027-01-01");
        assert_eq!(request.tbs, None);
    }

    #[test]
    fn date_operators_precede_a_long_site_list() {
        let domains: Vec<String> = (0..20).map(|i| format!("\"d{i}.com\"")).collect();
        let request = build_request(&format!(
            r#"{{"query":"q","freshness":"2026-01-02to2026-12-31","include_domains":[{}]}}"#,
            domains.join(",")
        ));
        assert!(
            request
                .q
                .starts_with("q after:2026-01-02 before:2027-01-01 site:d0.com OR ")
        );
        assert!(request.q.ends_with(" OR site:d19.com"));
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
            r#"{"provider":"search_api","query":"rust","latency":1.25}"#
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
                r#"{"provider":"search_api","query":"q"}"#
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
                    {"link": "https://www.google.com/goto?url=CAES3"}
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
            [
                "https://www.google.com/goto?url=CAES2",
                "https://www.google.com/goto?url=CAES3"
            ]
        );
    }
}
