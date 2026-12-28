//! Only an admitted Sessions request can bind these functions to a project.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeSet, HashMap};

use super::AgentTool;
use crate::types::agent_sessions::requests::SessionRequestError;
use crate::types::agent_sessions::{SessionItem, SessionTurnIdentity};
use crate::types::io::{InOutItem, InputContent, InputItem, InputMessageContent, ItemLimit, OutputItem};
use crate::types::tools::{FunctionToolParam, NonEmptyToolName};
use crate::utils::common::deserialize_from_str;

#[derive(Clone, Debug)]
pub struct HistoryAccess {
    pub(crate) tenant: String,
    pub(crate) session: String,
    pub(crate) stores: BTreeSet<String>,
}

impl HistoryAccess {
    pub(crate) fn for_turn(identity: &SessionTurnIdentity, tools: &[AgentTool]) -> Option<Self> {
        let stores: BTreeSet<_> = tools
            .iter()
            .filter_map(|tool| match tool {
                AgentTool::History(history) => history.store_id.clone(),
                _ => None,
            })
            .collect();
        (!stores.is_empty()).then(|| Self {
            tenant: identity.tenant_id.clone(),
            session: identity.session_id.clone(),
            stores,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum HistoryOperation {
    Search,
    List,
    Read,
}

impl HistoryOperation {
    pub(crate) const ALL: [Self; 3] = [Self::Search, Self::List, Self::Read];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Search => "history.search",
            Self::List => "history.list",
            Self::Read => "history.read",
        }
    }

    pub(crate) fn declaration(self) -> Result<FunctionToolParam, SessionRequestError> {
        let name = NonEmptyToolName::try_from(self.name())
            .map_err(|_| SessionRequestError::invalid("Invalid history operation.", Some("agent.tools")))?;
        let (description, properties, required) = match self {
            Self::Search => (
                "Search messages in attached sessions. Optionally restrict to a session ID.",
                json!({"query":{"type":"string","minLength":1},"session_id":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":100},"cursor":{"type":"string"}}),
                vec!["query"],
            ),
            Self::List => (
                "List message references and snippets in a session. Continue using next_cursor.",
                json!({"session_id":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":100},"cursor":{"type":"string"}}),
                vec!["session_id"],
            ),
            Self::Read => (
                "Read the original message using the exact reference from history.search or history.list.",
                json!({"ref":{"type":"object","properties":{"session_id":{"type":"string"},"turn_id":{"type":"string"},"item_id":{"type":"string"}},"required":["session_id","turn_id","item_id"],"additionalProperties":false},"offset":{"type":"integer","minimum":0},"limit_chars":{"type":"integer","minimum":1}}),
                vec!["ref"],
            ),
        };
        Ok(FunctionToolParam {
            name,
            description: Some(description.into()),
            parameters: Some(
                json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
            ),
            strict: None,
            defer_loading: Some(false),
            async_execution: Some(false),
            extra: HashMap::new(),
        })
    }

    pub(crate) fn parse(self, arguments: &str) -> Result<HistoryQuery, &'static str> {
        const INVALID: &str = "Invalid history arguments.";
        let query = match self {
            Self::Search => deserialize_from_str(arguments).map(HistoryQuery::Search),
            Self::List => deserialize_from_str(arguments).map(HistoryQuery::List),
            Self::Read => deserialize_from_str(arguments).map(HistoryQuery::Read),
        }
        .map_err(|_| INVALID)?;
        if query.page().0 == 0 {
            return Err(INVALID);
        }
        Ok(query)
    }
}

#[derive(Deserialize)]
pub(crate) struct HistorySearch {
    pub query: String,
    pub session_id: Option<String>,
    #[serde(default)]
    pub limit: ItemLimit,
    pub cursor: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct HistoryList {
    pub session_id: String,
    #[serde(default)]
    pub limit: ItemLimit,
    pub cursor: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct HistoryRead {
    pub r#ref: HistoryRef,
    #[serde(default)]
    pub offset: usize,
    pub limit_chars: Option<usize>,
}

impl HistoryRead {
    pub(crate) fn answer(&self, reference: HistoryRef, text: &str, created_at: String) -> HistoryAnswer {
        let total = text.chars().count();
        let count = self.limit_chars.unwrap_or(total);
        let end = self.offset.saturating_add(count);
        HistoryAnswer::Message {
            r#ref: reference,
            text: text.chars().skip(self.offset).take(count).collect(),
            created_at,
            next_offset: (end < total).then_some(end),
        }
    }
}

pub(crate) enum HistoryQuery {
    Search(HistorySearch),
    List(HistoryList),
    Read(HistoryRead),
}

impl HistoryQuery {
    pub(crate) fn empty(&self) -> Option<HistoryAnswer> {
        match self {
            Self::Search(_) => Some(HistoryAnswer::Hits {
                hits: Vec::new(),
                partial: false,
                next_cursor: None,
            }),
            Self::List(_) => Some(HistoryAnswer::Items {
                items: Vec::new(),
                next_cursor: None,
            }),
            Self::Read(_) => None,
        }
    }

    pub(crate) fn session(&self) -> Option<&str> {
        match self {
            Self::Search(query) => query.session_id.as_deref(),
            Self::List(query) => Some(&query.session_id),
            Self::Read(query) => Some(&query.r#ref.session),
        }
    }

    pub(crate) fn page(&self) -> (usize, Option<&str>) {
        match self {
            Self::Search(query) => (query.limit.get(), query.cursor.as_deref()),
            Self::List(query) => (query.limit.get(), query.cursor.as_deref()),
            Self::Read(_) => (1, None),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct HistoryRef {
    #[serde(rename = "session_id")]
    pub session: String,
    #[serde(rename = "turn_id")]
    pub turn: String,
    #[serde(rename = "item_id")]
    pub item: String,
}

/// A cursor identifies the last returned canonical row. It carries no authority; each page rechecks access.
#[derive(Deserialize, Serialize)]
pub(crate) struct HistoryCursor {
    pub session_id: String,
    pub seq: i64,
}

impl HistoryCursor {
    pub(crate) fn decode(value: &str) -> Option<Self> {
        let bytes = URL_SAFE_NO_PAD.decode(value).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    pub(crate) fn encode(&self) -> Result<String, serde_json::Error> {
        serde_json::to_vec(self).map(|bytes| URL_SAFE_NO_PAD.encode(bytes))
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct HistoryHit {
    pub r#ref: HistoryRef,
    pub snippet: String,
    pub created_at: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct HistoryEntry {
    #[serde(flatten)]
    pub hit: HistoryHit,
    pub r#type: &'static str,
    pub role: String,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum HistoryAnswer {
    Hits {
        hits: Vec<HistoryHit>,
        partial: bool,
        next_cursor: Option<String>,
    },
    Items {
        items: Vec<HistoryEntry>,
        next_cursor: Option<String>,
    },
    Message {
        r#ref: HistoryRef,
        text: String,
        created_at: String,
        next_offset: Option<usize>,
    },
}

impl SessionItem {
    /// Search only public message text. Never search serialized JSON, credentials or hidden reasoning.
    pub(crate) fn history_text(&self) -> Option<String> {
        let mut text = String::new();
        match &self.data {
            InOutItem::Input(InputItem::Message(message)) if matches!(message.role.as_str(), "user" | "assistant") => {
                match &message.content {
                    InputMessageContent::Text(value) => text.push_str(value),
                    InputMessageContent::Parts(parts) => {
                        for part in parts {
                            if let InputContent::InputText(part) | InputContent::OutputText(part) = part {
                                text.push_str(&part.text);
                            }
                        }
                    }
                }
            }
            InOutItem::Output(OutputItem::Message(message)) if message.role == "assistant" => {
                for part in &message.content {
                    text.push_str(part.text());
                }
            }
            _ => return None,
        }
        (!text.is_empty()).then_some(text)
    }
}
