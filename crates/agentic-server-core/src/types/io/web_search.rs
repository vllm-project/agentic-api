//! Model-facing `web_search` output shapes, and the call and output a stored `web_search_call` stands for.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use super::input::{FunctionToolResultMessage, InputFunctionToolCall};
use super::output::{WebSearchAction, WebSearchCall};
use crate::types::event::MessageStatus;
use crate::types::tools::names::WEB_SEARCH_TOOL_NAME;
use crate::utils::common::null_as_default;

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

/// Web and news results, each in provider order.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct WebSearchResultSections {
    pub(crate) web: Vec<WebSearchResult>,
    pub(crate) news: Vec<WebSearchResult>,
}

/// Model-facing `web_search` tool output; field order is the wire contract.
///
/// The executor serializes it once per call, with the provider's per-query metadata as `M`. The Messages adapter
/// reads it back and writes a native call's model-facing text with the same type, so the two cannot drift; a native
/// call, like a stored `web_search_call`, shows the model its results without metadata (`M = ()`).
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct WebSearchToolOutput<'a, M = ()> {
    pub(crate) query: Cow<'a, str>,
    pub(crate) queries: Cow<'a, [String]>,
    pub(crate) results: WebSearchResultSections,
    /// Per-query provider metadata; never read back.
    #[serde(skip_serializing_if = "Option::is_none", skip_deserializing)]
    pub(crate) metadata: Option<Vec<M>>,
}

/// The model-facing call a stored `web_search_call` stands for, under the item's id: one call carrying every query.
impl From<&WebSearchCall> for InputFunctionToolCall {
    fn from(call: &WebSearchCall) -> Self {
        let arguments = match &call.action {
            WebSearchAction::Search(search) if search.queries.as_ref().is_none_or(Vec::is_empty) => {
                serde_json::json!({ "queries": [search.query] })
            }
            WebSearchAction::Search(search) => serde_json::json!({ "queries": search.queries }),
            // Page actions take no search arguments.
            WebSearchAction::OpenPage(_) | WebSearchAction::FindInPage(_) => serde_json::json!({}),
        };
        Self {
            agent: call.agent.clone(),
            id: None,
            call_id: call.id.clone(),
            name: WEB_SEARCH_TOOL_NAME.to_owned(),
            namespace: None,
            arguments: arguments.to_string(),
            status: Some(MessageStatus::Completed),
            async_execution: false,
        }
    }
}

/// The model-facing output of a stored `web_search_call`. The public item keeps the queries and the sources' URLs and
/// titles, not the result text, so the output lists those sources; a page action shows the action taken.
impl From<&WebSearchCall> for FunctionToolResultMessage {
    fn from(call: &WebSearchCall) -> Self {
        let output = match &call.action {
            WebSearchAction::Search(search) => {
                let queries = match search.queries.as_deref() {
                    Some(queries) if !queries.is_empty() => Cow::Borrowed(queries),
                    Some(_) | None => Cow::Owned(vec![search.query.clone()]),
                };
                let web = search
                    .sources
                    .iter()
                    .map(|source| WebSearchResult {
                        url: source.url.clone(),
                        title: source.title.clone(),
                        ..WebSearchResult::default()
                    })
                    .collect();
                serde_json::to_string(&WebSearchToolOutput::<()> {
                    query: Cow::Borrowed(&search.query),
                    queries,
                    results: WebSearchResultSections { web, news: Vec::new() },
                    metadata: None,
                })
            }
            action @ (WebSearchAction::OpenPage(_) | WebSearchAction::FindInPage(_)) => serde_json::to_string(action),
        };
        Self {
            id: None,
            status: Some(MessageStatus::Completed),
            call_id: call.id.clone(),
            output: output.unwrap_or_default().into(),
        }
    }
}
