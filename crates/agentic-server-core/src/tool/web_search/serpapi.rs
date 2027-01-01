//! SerpApi's Google Light backend for `web_search`.

use std::pin::Pin;

use reqwest::Client;
use serde::{Deserialize, Serialize};

use super::args::{SearchArgument, SearchScope, WebSearchArguments, clean_string, log_ignored_arguments};
use super::provider::{ProviderErrors, ProviderSettings, failure_from_status, redirect_free_client};
use super::{
    ApiKey, WebSearchProvider, WebSearchProviderMetadata, WebSearchProviderResponse, WebSearchResult, null_as_default,
    read_response_limited,
};
use crate::config::WebSearchProviderKind;
use crate::tool::handler::ToolError;
use crate::types::tools::WebSearchToolParam;

const KIND: WebSearchProviderKind = WebSearchProviderKind::SerpApi;
const IGNORED_ARGUMENTS: &[SearchArgument] = &[
    SearchArgument::Freshness,
    SearchArgument::Livecrawl,
    SearchArgument::LivecrawlFormats,
    SearchArgument::CrawlTimeout,
    SearchArgument::BoostDomains,
];

#[derive(Debug)]
pub(super) struct SerpApiSearchProvider {
    client: Client,
    api_key: Option<ApiKey>,
    endpoint: String,
}

impl SerpApiSearchProvider {
    pub(super) fn from_values(api_key: Option<String>, base_url: Option<String>) -> Self {
        let ProviderSettings { api_key, base_url } = ProviderSettings::from_values(KIND, api_key, base_url);
        let base_url = base_url.expect("SerpApi has a default base URL");
        Self {
            // A redirect can carry the key in the Location query string.
            client: redirect_free_client(),
            api_key,
            endpoint: format!("{base_url}/search.json"),
        }
    }
}

impl WebSearchProvider for SerpApiSearchProvider {
    fn search<'a>(
        &'a self,
        query: &'a str,
        args: &'a WebSearchArguments,
        config: &'a WebSearchToolParam,
    ) -> Pin<Box<dyn Future<Output = Result<WebSearchProviderResponse, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            let api_key = self.api_key.as_ref().ok_or_else(|| {
                ToolError::Config(format!(
                    "{} must be set to use the web_search tool",
                    KIND.default_api_key_env()
                ))
            })?;
            let scope = SearchScope::from_args_and_config(args, config, None)?;
            log_ignored_arguments(KIND, args, config, IGNORED_ARGUMENTS);
            let q = scope.google_query(query.trim().into());
            let country = config
                .user_location
                .as_ref()
                .and_then(|location| location.country.as_deref())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .or(args.country.as_deref())
                .map(str::to_ascii_lowercase);
            let language = args.language.as_deref().map(str::to_ascii_lowercase);
            let safe = args
                .safesearch
                .as_deref()
                .filter(|value| value.eq_ignore_ascii_case("strict"))
                .map(|_| "active");
            let params = SearchParams {
                engine: "google_light",
                q: q.as_ref(),
                api_key: &api_key.0,
                gl: country.as_deref(),
                hl: language.as_deref(),
                safe,
            };
            let resp = self
                .client
                .get(&self.endpoint)
                .query(&params)
                .header("Accept", "application/json")
                .send()
                .await
                .map_err(|error| {
                    if error.is_timeout() {
                        ToolError::Execution("SerpApi search request timed out".to_owned())
                    } else {
                        ToolError::Execution(format!("SerpApi search request failed: {}", error.without_url()))
                    }
                })?;
            let status = resp.status();
            if status.is_redirection() {
                return Err(ToolError::Execution(format!("SerpApi returned {status}")));
            }
            if !status.is_success() {
                return Err(failure_from_status(resp, KIND, &ProviderErrors::NONE).await);
            }
            let body = read_response_limited(resp, KIND).await?;
            let response: SerpApiResponse = serde_json::from_str(&body)
                .map_err(|_| ToolError::Execution("SerpApi search returned invalid JSON".to_owned()))?;
            let web = match response.error.as_deref() {
                Some(error) if error.contains("hasn't returned any results") => Vec::new(),
                // The provider may echo the key or full URL in its error.
                Some(_) => return Err(ToolError::Execution("SerpApi reported a search error".to_owned())),
                None => {
                    let filter = scope.domain_filter();
                    response
                        .organic_results
                        .into_iter()
                        .filter(|hit| !hit.link.trim().is_empty() && (filter.is_empty() || filter.allows(&hit.link)))
                        .take(scope.count.map_or(usize::MAX, usize::from))
                        .map(Into::into)
                        .collect()
                }
            };
            Ok(WebSearchProviderResponse {
                web,
                news: Vec::new(),
                metadata: WebSearchProviderMetadata {
                    provider: KIND,
                    query: query.to_owned(),
                    search_uuid: None,
                    latency: None,
                },
            })
        })
    }
}

#[derive(Serialize)]
struct SearchParams<'a> {
    engine: &'static str,
    q: &'a str,
    api_key: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    gl: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hl: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    safe: Option<&'static str>,
}

#[derive(Deserialize)]
struct SerpApiResponse {
    #[serde(default, deserialize_with = "null_as_default")]
    organic_results: Vec<SerpApiResult>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct SerpApiResult {
    #[serde(default, deserialize_with = "null_as_default")]
    link: String,
    title: Option<String>,
    snippet: Option<String>,
    date: Option<String>,
}

impl From<SerpApiResult> for WebSearchResult {
    fn from(hit: SerpApiResult) -> Self {
        Self {
            url: match hit.link.trim() {
                trimmed if trimmed.len() == hit.link.len() => hit.link,
                trimmed => trimmed.to_owned(),
            },
            title: clean_string(hit.title.as_deref()),
            description: clean_string(hit.snippet.as_deref()),
            page_age: clean_string(hit.date.as_deref()),
            ..Self::default()
        }
    }
}
