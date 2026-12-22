//! Agents presentation of shared web-search, MCP, and reasoning output.

use rmcp::model::{CallToolResult, Content};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::types::io::output::{WebSearchAction, WebSearchActionFindInPage, WebSearchActionOpenPage};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionWebSearchAction {
    Search {
        query: String,
        queries: Option<Vec<String>>,
    },
    OpenPage(WebSearchActionOpenPage),
    FindInPage(WebSearchActionFindInPage),
}

impl From<WebSearchAction> for SessionWebSearchAction {
    fn from(action: WebSearchAction) -> Self {
        match action {
            WebSearchAction::Search(search) => Self::Search {
                query: search.query,
                queries: (search.queries.len() > 1).then_some(search.queries),
            },
            WebSearchAction::OpenPage(page) => Self::OpenPage(page),
            WebSearchAction::FindInPage(page) => Self::FindInPage(page),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionMcpResult {
    #[serde(rename = "_meta")]
    pub metadata: Option<Map<String, Value>>,
    #[cfg_attr(feature = "openapi", schema(value_type = Vec<Object>))]
    pub content: Vec<Content>,
    #[serde(rename = "structuredContent")]
    pub structured_content: Option<Value>,
}

impl From<CallToolResult> for SessionMcpResult {
    fn from(result: CallToolResult) -> Self {
        Self {
            metadata: result.meta.map(|meta| meta.0),
            content: result.content,
            structured_content: result.structured_content,
        }
    }
}
