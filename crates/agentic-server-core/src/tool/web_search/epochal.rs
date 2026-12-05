//! Epochal Search API provider for `web_search`.
//!
//! Owns request shaping against Epochal's `POST /v1/search` and the mapping of
//! its JSON envelope onto the provider-neutral [`WebSearchProviderResponse`].
//! Epochal differs from the other providers in ways the gateway adapts here
//! rather than surfacing to the model:
//!
//! - the request is a JSON body and the API key is sent only as an `x-api-key`
//!   header, never in the body;
//! - `domains` / `exclude_domains` are applied server-side and are still
//!   enforced client-side through [`DomainFilter`]. Epochal takes at most
//!   [`EPOCHAL_MAX_DOMAINS`] entries, so only the first ones are forwarded and
//!   the rest is left to the filter;
//! - `num_results` is capped at [`EPOCHAL_MAX_RESULTS`] and clamped instead of rejected;
//! - `freshness` maps to the `published_after` / `published_before` instants,
//!   since Epochal has no relative keyword;
//! - `country` maps to `location` and `language` to a one-entry `languages`;
//! - `safesearch` and the You.com-specific arguments have no Epochal parameter
//!   and are dropped;
//! - every hit lands in the `web` section and `news` stays empty.
//!
//! `Accept-Encoding` is deliberately never sent: the core `reqwest` build has no
//! `gzip` feature, so a compressed body could not be decoded.

use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::Arc;

use chrono::{DateTime, Days, Months, NaiveDate, NaiveTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use super::args::{
    Freshness, SearchArgument, SearchScope, WebSearchArguments, clean_string, log_ignored_arguments,
    retain_allowed_results,
};
use super::provider::{BillingStatus, ProviderErrors, ProviderSettings, failure_from_status};
use super::{
    ApiKey, WebSearchProvider, WebSearchProviderMetadata, WebSearchProviderResponse, WebSearchResult, null_as_default,
    read_response_limited,
};
use crate::config::WebSearchProviderKind;
use crate::tool::domain_policy::DomainFilter;
use crate::tool::handler::ToolError;
use crate::types::tools::WebSearchToolParam;

pub(crate) const EPOCHAL_API_KEY: &str = WebSearchProviderKind::Epochal.default_api_key_env();

/// Largest `num_results` Epochal accepts per request.
pub(crate) const EPOCHAL_MAX_RESULTS: u8 = 20;

/// Most entries Epochal accepts across `domains` and `exclude_domains`.
pub(crate) const EPOCHAL_MAX_DOMAINS: usize = 200;

const SEARCH_PATH: &str = "/v1/search";
/// Epochal answers `402` when the organization has used its free requests or
/// its credits.
const ERRORS: ProviderErrors = ProviderErrors {
    billing_statuses: &[BillingStatus {
        code: 402,
        meaning: "the organization is out of free requests or credits",
    }],
    retry_after_headers: &[],
};

#[derive(Debug, Clone)]
pub(crate) struct EpochalSearchProvider {
    client: Arc<reqwest::Client>,
    api_key: Option<ApiKey>,
    base_url: String,
    max_concurrent_requests: NonZeroUsize,
}

impl EpochalSearchProvider {
    /// Builds a provider from optional environment-style values: a blank key
    /// counts as unset and fails at execution time; a blank base URL falls back
    /// to Epochal's public endpoint.
    pub(crate) fn from_values(
        client: Arc<reqwest::Client>,
        api_key: Option<String>,
        base_url: Option<String>,
        max_concurrent_requests: NonZeroUsize,
    ) -> Self {
        let ProviderSettings { api_key, base_url } =
            ProviderSettings::from_values(WebSearchProviderKind::Epochal, api_key, base_url);
        Self {
            client,
            api_key,
            base_url: base_url.unwrap_or_default(),
            max_concurrent_requests,
        }
    }

    fn request_builder(&self, api_key: &ApiKey, body: Vec<u8>) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}{SEARCH_PATH}", self.base_url))
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .header("x-api-key", &api_key.0)
            .body(body)
    }
}

impl WebSearchProvider for EpochalSearchProvider {
    fn search<'a>(
        &'a self,
        query: &'a str,
        args: &'a WebSearchArguments,
        config: &'a WebSearchToolParam,
    ) -> Pin<Box<dyn Future<Output = Result<WebSearchProviderResponse, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            let api_key = self.api_key.as_ref().ok_or_else(|| {
                ToolError::Config(format!("{EPOCHAL_API_KEY} must be set to use the web_search tool"))
            })?;
            let request = EpochalSearchRequest::from_args_and_config(query, args, config, Utc::now())?;
            let body = serde_json::to_vec(&request.body)
                .map_err(|e| ToolError::Execution(format!("failed to serialize Epochal search request: {e}")))?;
            let resp = self
                .request_builder(api_key, body)
                .send()
                .await
                .map_err(|e| ToolError::Execution(format!("Epochal search request failed: {e}")))?;

            let status = resp.status();
            if !status.is_success() {
                return Err(failure_from_status(resp, WebSearchProviderKind::Epochal, &ERRORS).await);
            }

            let response_text = read_response_limited(resp, WebSearchProviderKind::Epochal).await?;
            let response: EpochalSearchResponse = serde_json::from_str(&response_text)
                .map_err(|e| ToolError::Execution(format!("Epochal search returned invalid JSON: {e}")))?;
            Ok(response.into_provider_response(&request.body.query, &request.domain_filter))
        })
    }

    fn max_concurrent_requests(&self) -> Option<NonZeroUsize> {
        Some(self.max_concurrent_requests)
    }
}

/// Epochal's `POST /v1/search` body, derived from the model's arguments and
/// the request-level tool configuration, plus the client-side [`DomainFilter`]
/// that re-checks Epochal's own domain filtering.
#[derive(Debug, PartialEq, Eq)]
struct EpochalSearchRequest {
    body: EpochalSearchBody,
    domain_filter: DomainFilter,
}

/// JSON body sent to Epochal. Field order is the serialized order; `None` and
/// empty lists are omitted so the payload only carries what the model asked for.
#[derive(Debug, PartialEq, Eq, Serialize)]
struct EpochalSearchBody {
    query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    num_results: Option<u8>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    domains: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    exclude_domains: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    languages: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    published_after: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    published_before: Option<String>,
}

impl EpochalSearchRequest {
    /// `now` is the instant the relative `freshness` keywords count back from.
    fn from_args_and_config(
        query: &str,
        args: &WebSearchArguments,
        config: &WebSearchToolParam,
        now: DateTime<Utc>,
    ) -> Result<Self, ToolError> {
        let scope = SearchScope::from_args_and_config(args, config, Some(EPOCHAL_MAX_RESULTS))?;
        log_ignored_arguments(WebSearchProviderKind::Epochal, args, config, IGNORED_ARGUMENTS);
        let location = config
            .user_location
            .as_ref()
            .and_then(|location| clean_string(location.country.as_deref()))
            .or_else(|| args.country.clone())
            .map(|value| value.to_ascii_uppercase());
        let (published_after, published_before) = args
            .freshness
            .map(|freshness| epochal_freshness(freshness, now))
            .unwrap_or_default();
        Ok(Self {
            body: EpochalSearchBody {
                query: query.trim().to_owned(),
                num_results: scope.count,
                domains: epochal_domains(scope.include_domains.as_deref()),
                exclude_domains: epochal_domains(scope.exclude_domains.as_deref()),
                languages: args.language.iter().cloned().collect(),
                location,
                published_after,
                published_before,
            },
            domain_filter: scope.domain_filter(),
        })
    }
}

/// The part of a domain list Epochal can apply server-side: the first
/// [`EPOCHAL_MAX_DOMAINS`] entries. A longer list would fail the whole search,
/// so the entries past the limit are left to the client-side [`DomainFilter`]
/// alone. With more than [`EPOCHAL_MAX_DOMAINS`] allowed domains the search
/// itself only covers the first ones.
fn epochal_domains(domains: Option<&[String]>) -> Vec<String> {
    let all = domains.unwrap_or_default();
    if all.len() > EPOCHAL_MAX_DOMAINS {
        tracing::debug!(
            declared = all.len(),
            forwarded = EPOCHAL_MAX_DOMAINS,
            "left web_search domain entries past Epochal's limit to the gateway filter"
        );
    }
    all.iter().take(EPOCHAL_MAX_DOMAINS).cloned().collect()
}

/// `safesearch` has no Epochal parameter; You.com-specific arguments have no
/// Epochal equivalent and are dropped; `boost_domains` has no filtering
/// semantics, so it is dropped too.
const IGNORED_ARGUMENTS: &[SearchArgument] = &[
    SearchArgument::Safesearch,
    SearchArgument::Livecrawl,
    SearchArgument::LivecrawlFormats,
    SearchArgument::CrawlTimeout,
    SearchArgument::BoostDomains,
];

/// Renders the typed freshness filter as Epochal's `published_after` /
/// `published_before` pair of RFC 3339 instants.
///
/// Epochal has no relative keyword, so `day`, `week`, `month`, and `year`
/// become a `published_after` counted back from `now`. The gateway's
/// `YYYY-MM-DDtoYYYY-MM-DD` range is inclusive, while Epochal documents
/// `published_after` as "on or after" and `published_before` as "before", so
/// the range runs from the start of `from` to the start of the day after
/// `to`; an end date that cannot be widened (the edge of the calendar) is sent
/// as-is.
fn epochal_freshness(freshness: Freshness, now: DateTime<Utc>) -> (Option<String>, Option<String>) {
    let since = match freshness {
        Freshness::Day => now.checked_sub_days(Days::new(1)),
        Freshness::Week => now.checked_sub_days(Days::new(7)),
        Freshness::Month => now.checked_sub_months(Months::new(1)),
        Freshness::Year => now.checked_sub_months(Months::new(12)),
        Freshness::Range { from, to } => {
            return (
                Some(rfc3339(start_of_day(from))),
                Some(rfc3339(start_of_day(to.succ_opt().unwrap_or(to)))),
            );
        }
    };
    (since.map(rfc3339), None)
}

fn start_of_day(date: NaiveDate) -> DateTime<Utc> {
    date.and_time(NaiveTime::MIN).and_utc()
}

fn rfc3339(instant: DateTime<Utc>) -> String {
    instant.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Epochal's `POST /v1/search` envelope. Only `results` and `request_id` are
/// modeled; unknown keys are ignored so upstream additions never break the
/// provider.
#[derive(Debug, Default, Deserialize)]
struct EpochalSearchResponse {
    #[serde(default, deserialize_with = "null_as_default")]
    results: Vec<EpochalResult>,
    #[serde(default)]
    request_id: Option<String>,
}

/// One Epochal hit. `snippet` is the passage of the page that matches the
/// query; `text`, `domain`, `language`, and `entity` are not modeled.
#[derive(Debug, Default, Deserialize)]
struct EpochalResult {
    #[serde(default)]
    url: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    snippet: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
}

impl From<EpochalResult> for WebSearchResult {
    fn from(result: EpochalResult) -> Self {
        Self {
            url: result.url.trim().to_owned(),
            title: clean_string(result.title.as_deref()),
            description: clean_string(result.snippet.as_deref()),
            snippets: Vec::new(),
            page_age: clean_string(result.published_at.as_deref()),
            contents: None,
        }
    }
}

impl EpochalSearchResponse {
    fn into_provider_response(self, query: &str, domain_filter: &DomainFilter) -> WebSearchProviderResponse {
        let mut web: Vec<WebSearchResult> = self
            .results
            .into_iter()
            .map(WebSearchResult::from)
            .filter(|result| !result.url.is_empty())
            .collect();
        retain_allowed_results(domain_filter, &mut web);
        WebSearchProviderResponse {
            web,
            news: Vec::new(),
            metadata: WebSearchProviderMetadata {
                provider: WebSearchProviderKind::Epochal,
                query: query.to_owned(),
                search_uuid: clean_string(self.request_id.as_deref()),
                latency: None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::tools::WebSearchUserLocation;

    fn build_provider(api_key: Option<&str>, base_url: Option<&str>) -> EpochalSearchProvider {
        EpochalSearchProvider::from_values(
            Arc::new(reqwest::Client::new()),
            api_key.map(str::to_owned),
            base_url.map(str::to_owned),
            NonZeroUsize::new(5).unwrap(),
        )
    }

    fn args(json: &str) -> WebSearchArguments {
        WebSearchArguments::from_json(json).unwrap()
    }

    fn now() -> DateTime<Utc> {
        "2026-03-31T12:34:56Z".parse().unwrap()
    }

    fn build_request(json: &str) -> EpochalSearchRequest {
        EpochalSearchRequest::from_args_and_config("q", &args(json), &WebSearchToolParam::default(), now()).unwrap()
    }

    fn body_json(request: &EpochalSearchRequest) -> serde_json::Value {
        serde_json::to_value(&request.body).unwrap()
    }

    #[test]
    fn request_targets_the_search_endpoint_with_the_key_header() {
        let provider = build_provider(Some("k"), None);
        let request = provider
            .request_builder(provider.api_key.as_ref().unwrap(), Vec::new())
            .build()
            .unwrap();
        assert_eq!(request.method(), reqwest::Method::POST);
        assert_eq!(request.url().as_str(), "https://api.epochal.com/v1/search");
        assert_eq!(request.headers()["x-api-key"], "k");
        assert!(request.headers().get("Authorization").is_none());
        assert!(request.headers().get("Accept-Encoding").is_none());
    }

    #[test]
    fn request_renders_every_argument_in_epochal_syntax() {
        let request = EpochalSearchRequest::from_args_and_config(
            "  rust async  ",
            &args(
                r#"{"query":"rust async","count":7,"freshness":"week","language":"en-GB","safesearch":"strict","country":"gb","livecrawl":"web","exclude_domains":[" Spam.example ", ""]}"#,
            ),
            &WebSearchToolParam::default(),
            now(),
        )
        .unwrap();
        assert_eq!(
            body_json(&request),
            serde_json::json!({
                "query": "rust async",
                "num_results": 7,
                "exclude_domains": ["Spam.example"],
                "languages": ["en-GB"],
                "location": "GB",
                "published_after": "2026-03-24T12:34:56Z"
            }),
            "arguments without an Epochal parameter are not forwarded"
        );
        assert!(!request.domain_filter.allows("https://spam.example/x"));
        assert!(request.domain_filter.allows("https://other.org/x"));
    }

    #[test]
    fn request_omits_optional_fields() {
        let request = build_request(r#"{"query":"q"}"#);
        assert_eq!(body_json(&request), serde_json::json!({"query": "q"}));
        assert!(request.domain_filter.is_empty());
        assert!(!serde_json::to_string(&request.body).unwrap().contains("api_key"));
    }

    #[test]
    fn freshness_renders_published_instants() {
        let after = |freshness| epochal_freshness(freshness, now());
        assert_eq!(after(Freshness::Day), (Some("2026-03-30T12:34:56Z".to_owned()), None));
        assert_eq!(after(Freshness::Week), (Some("2026-03-24T12:34:56Z".to_owned()), None));
        // One calendar month back from March 31 is the last day of February.
        assert_eq!(after(Freshness::Month), (Some("2026-02-28T12:34:56Z".to_owned()), None));
        assert_eq!(after(Freshness::Year), (Some("2025-03-31T12:34:56Z".to_owned()), None));

        // `published_before` is exclusive, so the inclusive end date is widened by one day.
        let request = build_request(r#"{"query":"q","freshness":"2026-01-02to2026-02-28"}"#);
        assert_eq!(body_json(&request)["published_after"], "2026-01-02T00:00:00Z");
        assert_eq!(body_json(&request)["published_before"], "2026-03-01T00:00:00Z");
    }

    #[test]
    fn location_prefers_the_tool_user_location_over_the_model_country() {
        let config = WebSearchToolParam {
            user_location: Some(WebSearchUserLocation {
                country: Some(" us ".to_owned()),
                ..WebSearchUserLocation::default()
            }),
            ..WebSearchToolParam::default()
        };
        let request =
            EpochalSearchRequest::from_args_and_config("q", &args(r#"{"query":"q","country":"de"}"#), &config, now())
                .unwrap();
        assert_eq!(body_json(&request)["location"], "US");
    }

    #[test]
    fn request_forwards_domains_and_at_most_the_documented_number() {
        let request = build_request(r#"{"query":"q","include_domains":["docs.rs","github.com/rust-lang"]}"#);
        assert_eq!(
            body_json(&request)["domains"],
            serde_json::json!(["docs.rs", "github.com/rust-lang"])
        );
        assert!(body_json(&request).get("exclude_domains").is_none());

        let domains: Vec<String> = (0..=EPOCHAL_MAX_DOMAINS).map(|i| format!("\"d{i}.com\"")).collect();
        let request = build_request(&format!(r#"{{"query":"q","exclude_domains":[{}]}}"#, domains.join(",")));
        assert_eq!(request.body.exclude_domains.len(), EPOCHAL_MAX_DOMAINS);
        assert_eq!(request.body.exclude_domains[199], "d199.com");
        assert!(
            !request.domain_filter.allows("https://d200.com/x"),
            "entries past the limit are still filtered by the gateway"
        );
    }

    #[test]
    fn response_maps_results_and_tolerates_unknown_fields() {
        let response: EpochalSearchResponse = serde_json::from_str(
            r#"{
                "request_id": "7c2e5f0a-93b4-4d1e-a6f8-2b0c9e4d7a15",
                "results": [
                    {
                        "title": " Rust ",
                        "url": " https://www.rust-lang.org/ ",
                        "snippet": " A language empowering everyone ",
                        "text": "full page text",
                        "published_at": "2026-01-02T03:04:05Z",
                        "domain": "rust-lang.org",
                        "language": "en",
                        "entity": null
                    },
                    {"url": "https://example.com/undated", "title": "", "snippet": "", "published_at": null},
                    {"url": "", "title": "no url"}
                ],
                "entities": []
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
                    page_age: Some("2026-01-02T03:04:05Z".to_owned()),
                    contents: None,
                },
                WebSearchResult {
                    url: "https://example.com/undated".to_owned(),
                    ..WebSearchResult::default()
                },
            ]
        );
        assert!(response.news.is_empty());
        assert_eq!(
            serde_json::to_string(&response.metadata).unwrap(),
            r#"{"provider":"epochal","query":"rust","search_uuid":"7c2e5f0a-93b4-4d1e-a6f8-2b0c9e4d7a15"}"#
        );
    }

    #[test]
    fn response_tolerates_missing_and_null_fields() {
        for body in ["{}", r#"{"results":null,"request_id":null}"#] {
            let response: EpochalSearchResponse = serde_json::from_str(body).unwrap();
            let response = response.into_provider_response("q", &DomainFilter::default());
            assert!(response.web.is_empty());
            assert!(response.news.is_empty());
            assert_eq!(
                serde_json::to_string(&response.metadata).unwrap(),
                r#"{"provider":"epochal","query":"q"}"#
            );
        }
    }
}
